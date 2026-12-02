//! The progress message: one Slack message per turn that lists the tools the agent runs,
//! updated in place and folded away when the turn ends. Includes the Edit diff rendering.

use crate::chat::ThreadKey;
use serde_json::json;

// ─── Progress message (progress sticky) ────────────────────────────────────
//
// StickyBoard is pure state — it does no Slack I/O. The flush loop in main looks at
// what `take_dirty` / `settle` return and does the post/update/delete through Api.

/// State of a tool row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    Done,
    Error,
    Deny,
}

impl ToolStatus {
    /// hook event → tool state. Anything that is not the end of a call is still running (Pending).
    /// A call that **fails gets no PostToolUse** — Claude Code sends `PostToolUseFailure` instead, so
    /// without it a failed row would sit at ◌ forever and break the fold run around it.
    /// Among failures, permission denials go to 🚫 instead of × (judged by the result text).
    pub fn of(hook_event_name: &str, is_error: bool, result_text: &str) -> ToolStatus {
        let failed = match hook_event_name {
            // Refused by the auto mode classifier before it ran (its own hook: no Post* comes)
            "PermissionDenied" => return ToolStatus::Deny,
            "PostToolUseFailure" => true,
            "PostToolUse" => is_error,
            _ => return ToolStatus::Pending,
        };
        if !failed {
            return ToolStatus::Done;
        }
        let t = result_text.to_lowercase();
        if ["deni", "permission", "not allowed", "blocked"]
            .iter()
            .any(|p| t.contains(p))
        {
            ToolStatus::Deny
        } else {
            ToolStatus::Error
        }
    }

}

/// What gets folded. Rows are merged into one line **only when completed ones run consecutively**.
/// Running (◌) and failed (×/🚫) rows are never folded — what is happening now must always stay visible.
const FOLD_READ: [&str; 1] = ["Read"];
const FOLD_SEARCH: [&str; 2] = ["Grep", "Glob"];

/// Editing tools (they get a diff, so they are never folded).
pub const EDIT_TOOLS: [&str; 3] = ["Edit", "MultiEdit", "Write"];

/// Edit/MultiEdit/Write show **what changed** as a git-style unified diff under the row.
/// No new plumbing is needed: PostToolUse's `tool_input` already carries
/// `old_string`/`new_string` (Edit), `edits[]` (MultiEdit) and `content` (Write).
/// The fence is tagged ```diff, so Slack colors removed lines red and added lines green — that needs the
/// message to go out as a `markdown` block (the sticky does; see `flush_sticky`), since plain mrkdwn drops
/// the language hint. The one-character prefix (`-` removed / `+` added / ` ` context) is git's own. Shown **only on done rows** and **only on main-session rows**
/// (a folded subagent window stays one line per row).
const DIFF_CTX: usize = 3;
const DIFF_MAX_LINES: usize = 16;
const DIFF_MAX_BYTES: usize = 900;
const DIFF_MAX_LINE: usize = 120;
/// Upper bound for building the LCS DP table. Beyond it we fall back to a naive "delete all + add all" (the output is clipped above anyway).
const DIFF_MAX_INPUT_LINES: usize = 200;

/// Break runs of ``` with a zero-width space before clipping. A single bare ``` line
/// **closes our fence early**, so it must always be neutralized on the content side.
fn clip_diff_line(s: &str) -> String {
    fn flush(out: &mut String, run: usize) {
        for k in 0..run {
            if run >= 3 && k > 0 {
                out.push('\u{200b}');
            }
            out.push('`');
        }
    }
    let mut out = String::new();
    let mut run = 0usize;
    for c in s.chars() {
        if c == '`' {
            run += 1;
            continue;
        }
        flush(&mut out, run);
        run = 0;
        out.push(c);
    }
    flush(&mut out, run);
    if out.chars().count() > DIFF_MAX_LINE {
        return out.chars().take(DIFF_MAX_LINE).chain(['…']).collect();
    }
    out
}

/// Line-level LCS diff — the shape git produces (matches are context, the rest is `-`/`+`). Edit works on
/// small fragments, so O(n·m) is enough.
pub fn diff_lines(old_text: &str, new_text: &str) -> Vec<(char, String)> {
    let split = |t: &str| -> Vec<String> {
        if t.is_empty() {
            Vec::new()
        } else {
            t.split('\n').map(str::to_string).collect()
        }
    };
    let (a, b) = (split(old_text), split(new_text));
    if a.len() > DIFF_MAX_INPUT_LINES || b.len() > DIFF_MAX_INPUT_LINES {
        return a
            .into_iter()
            .map(|s| ('-', s))
            .chain(b.into_iter().map(|s| ('+', s)))
            .collect();
    }
    let (n, m) = (a.len(), b.len());
    // dp[i][j] = length of the longest common subsequence of a[i..] and b[j..]
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if a[i] == b[j] {
            out.push((' ', a[i].clone()));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push(('-', a[i].clone()));
            i += 1;
        } else {
            out.push(('+', b[j].clone()));
            j += 1;
        }
    }
    out.extend(a[i..].iter().map(|s| ('-', s.clone())));
    out.extend(b[j..].iter().map(|s| ('+', s.clone())));
    out
}

/// Fold the diff into git-style hunks: keep only `DIFF_CTX` lines of context around each change and
/// replace any other unchanged stretch with a single `…` line.
fn collapse_hunk(diff: &[(char, String)]) -> Vec<String> {
    let mut keep = vec![false; diff.len()];
    for (idx, (t, _)) in diff.iter().enumerate() {
        if *t == ' ' {
            continue;
        }
        let lo = idx.saturating_sub(DIFF_CTX);
        let hi = (idx + DIFF_CTX).min(diff.len().saturating_sub(1));
        keep[lo..=hi].fill(true);
    }
    let mut out = Vec::new();
    let mut gap = false;
    for (idx, (t, s)) in diff.iter().enumerate() {
        if keep[idx] {
            out.push(format!("{t}{}", clip_diff_line(s)));
            gap = false;
        } else if !gap {
            out.push("…".to_string());
            gap = true;
        }
    }
    out
}

/// The diff appended to a tool row. It returns **the continuation of the row** in the form `" (+A -R)\n```…```"`,
/// or `None` when there is nothing to show (no text change / no input).
/// MultiEdit hunks are separated by `…`.
pub fn render_edit_diff(name: &str, input: &serde_json::Value) -> Option<String> {
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    let hunks: Vec<(String, String)> = match name {
        "MultiEdit" => input["edits"]
            .as_array()
            .map(|es| {
                es.iter()
                    .map(|e| (text(&e["old_string"]), text(&e["new_string"])))
                    .collect()
            })
            .unwrap_or_default(),
        "Write" => vec![(String::new(), text(&input["content"]))],
        _ => vec![(text(&input["old_string"]), text(&input["new_string"]))],
    };
    let (mut added, mut removed) = (0usize, 0usize);
    let mut rendered: Vec<String> = Vec::new();
    for (idx, (old, new)) in hunks.iter().enumerate() {
        let diff = diff_lines(old, new);
        added += diff.iter().filter(|(t, _)| *t == '+').count();
        removed += diff.iter().filter(|(t, _)| *t == '-').count();
        if idx > 0 {
            rendered.push("…".to_string());
        }
        rendered.extend(collapse_hunk(&diff));
    }
    if added == 0 && removed == 0 {
        return None;
    }
    let mut capped: Vec<String> = Vec::new();
    let (mut bytes, mut dropped) = (0usize, 0usize);
    for (k, ln) in rendered.iter().enumerate() {
        if capped.len() >= DIFF_MAX_LINES || bytes + ln.len() + 1 > DIFF_MAX_BYTES {
            dropped = rendered.len() - k;
            break;
        }
        bytes += ln.len() + 1;
        capped.push(ln.clone());
    }
    // The truncation footnote is **two lines** (the count on one line, then `…`)
    if dropped > 0 {
        capped.push(format!("(+{dropped} more)"));
        capped.push("…".to_string());
    }
    Some(format!(
        " (+{added} -{removed})\n```diff\n{}\n```",
        capped.join("\n")
    ))
}

/// Links a progress-message row to a subagent.
///
/// **Which subagent this row belongs to**, or **which subagent it started**.
/// Comes from the hook payload; all None for tool calls in the main session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentRef {
    /// id of the subagent that ran this row (top-level `agent_id` in the payload).
    pub agent_id: Option<String>,
    /// Name of that subagent (`agent_type`: Explore / general-purpose etc.).
    pub agent_type: Option<String>,
    /// id of the subagent an `Agent` row started (`tool_response.agentId` / `.agent_id`).
    pub spawned_agent_id: Option<String>,
    /// Name an `Agent` row launched with (`tool_input.name`). Needed to link background/teammate agents **by name**.
    /// **`summary` cannot stand in for it** — `Self::summarize("Agent", …)` returns `description`,
    /// a different field from the launch name (which reads `input.name`).
    pub launched_name: Option<String>,
}

/// One row of a progress message.
#[derive(Debug, Clone)]
pub enum RenderItem {
    Narration {
        text: String,
    },
    Tool {
        id: String,
        name: String,
        summary: String,
        status: ToolStatus,
        agent: AgentRef,
        /// Diff of an editing tool that finished (`" (+A -R)\n```…```"`).
        /// Built **when the event arrives, not at render time** — the progress message does not keep
        /// `tool_input`, so this is the only moment the input is at hand.
        diff: Option<String>,
    },
    /// Closing line for an interruption. A raw line with no glyph (the notice is pushed as is).
    Interrupted,
}

/// Prefix of a narration line. Slack turns ⏺ (U+23FA) into an emoji, so we use ●.
const NARR_GLYPH: &str = "●";
/// Slack strips the leading whitespace of a message's **first line** — NBSP included — so the top
/// tool row came out flush left while every row under it kept its indent. A zero-width space is not
/// whitespace and renders as nothing, so it holds the indent in place (added in `wrap_fences`).
const INDENT_GUARD: &str = "\u{200B}";
/// Line appended to the progress message when a permission prompt expires without anyone pressing it.
/// It carries TOOL_INDENT so it reads as a **note under**
/// the stalled tool row.
fn perm_timeout_line() -> String {
    crate::t!(
        "\u{A0}\u{A0}\u{A0}⚠️ No answer to the permission request — timed out",
        "\u{A0}\u{A0}\u{A0}⚠️ ツール許可の返事が無く、タイムアウトしました"
    )
}

/// Where a **folded card's row** is cut. The row running now is not cut at all — its box shows
/// the command whole, and Slack folds what does not fit behind Show more.
const SUMMARY_MAX: usize = 200;
/// Closing line for a round cut off by stop. It goes **under**
/// the progress so far — it shows the interruption while keeping "how far it got".
fn interrupted_notice() -> String {
    crate::t!("└ `Interrupted by user.`", "└ `人が作業を止めました`")
}


/// Result of settle — keep the progress message as a record, or delete it.
#[derive(Debug, PartialEq, Eq)]
pub enum StickyAction {
    Keep,
    Delete(String),
}

/// The progress message for one round.
#[derive(Default)]
struct Sticky {
    items: Vec<RenderItem>,
    posted_ts: Option<String>,
    /// A first post is out and its ts has not come back yet. **Nothing else may post this one**:
    /// the post happens off the loop, and without this a second flush one second later would open a
    /// second progress message in the same thread.
    posting: bool,
    dirty: bool,
    last_flush_ms: Option<u64>,
    /// A permission wait expired. The note stays until the next round.
    perm_timed_out: bool,
    /// Opened under an answer by work that went on after it. Narration here is **held** until a
    /// tool follows it: then it introduces that work and is drawn above it. Narration that no tool
    /// follows is the agent summing up its reply for its terminal, and is never drawn.
    after_answer: bool,
    held: Vec<String>,
    /// The round ended holding only prose while the first post was out: delete it on arrival.
    discard: bool,
}

/// thread_key → the progress message in flight. One per thread (no pagination).
#[derive(Default)]
pub struct StickyBoard {
    stickies: std::collections::HashMap<ThreadKey, Sticky>,
    /// Settled thread → **whether follow-up work after the answer may open a new progress message**.
    /// `true` is a round answered with reply/edit; `false` is a round that went silent via no_reply/react or an interruption.
    settled: std::collections::HashMap<ThreadKey, bool>,
    /// Threads whose turn is over (the agent stopped). The harness asks it to keep talking after
    /// that -- "your previous response had no visible output" -- so text and even tool calls trickle
    /// in for a while, aimed at its terminal, not at the thread. Nothing that arrives now may draw
    /// or open anything. Cleared at the next `on_turn_start`.
    closed: std::collections::HashSet<ThreadKey>,
}

impl StickyBoard {







    /// Drop hooks that arrive late after settling. Without this, an orphan progress message holding only
    /// "● …replied" appears (after no_reply, what should be silence looks like a message — reproduced 3 times in E2E).
    /// ponytail: silent after settling until the next turn. If resuming is needed, add the resume condition then
    fn settled(&self, key: &ThreadKey) -> bool {
        self.settled.contains_key(key)
    }

    /// The agent sometimes keeps working after answering (the "and also explain this" kind).
    /// Dropping that progress leaves nothing in Slack, so **open a new progress message under the answer**.
    ///
    /// Only one is opened per settle (later rows go into the same message). **Not opened for
    /// rounds that chose silence** — progress appearing after no_reply / react / an interruption
    /// makes what should be silence look like a message (the same accident as the caveat on `settled`).
    ///
    /// A new progress message may be opened **only when a real tool runs**
    /// (= proof that work continues after the answer). Only tool rows reach here; narration after
    /// an answer is dropped by `push_narration` and never arrives.
    ///
    /// Returns "whether this row may be drawn".
    /// `by_tool` = whether this row is a tool. **A round settled in silence resumes only on a tool** —
    /// if real work runs after no_reply / react, it needs a record.
    /// Narration alone does not open one.
    fn open_after_answer(&mut self, key: &ThreadKey, by_tool: bool) -> bool {
        // Work that starts after the turn ended is not the round continuing -- it is the agent
        // answering the harness. It gets no progress message of its own.
        if self.closed.contains(key) {
            return false;
        }
        match self.settled.get(key) {
            None => true, // not settled yet — business as usual
            Some(false) if !by_tool => false,
            _ => {
                self.settled.remove(key);
                self.stickies.insert(
                    key.clone(),
                    Sticky {
                        after_answer: true,
                        ..Sticky::default()
                    },
                );
                true
            }
        }
    }

    /// New round. The previous progress message stays in Slack as a record; we stop tracking it.
    pub fn on_turn_start(&mut self, key: &ThreadKey) {
        self.stickies.insert(key.clone(), Sticky::default());
        self.settled.remove(key);
        self.closed.remove(key);
    }

    /// The turn ended. The round **closes here**: text and tool calls keep trickling in for a while afterwards
    /// (the harness asks the agent to keep talking once the answer went out as a tool call alone),
    /// and none of it is addressed to the thread. Only `on_turn_start` opens it again.
    ///
    /// **A round that ends holding only the agent's prose is taken down.** A turn that no message
    /// opened (the agent woke itself with a booked look) owes the thread nothing, so it is never
    /// settled — and what it wrote for its terminal (often a lone ".") stayed in the thread as a
    /// progress message reading "● ." that nobody ever removed. Prose is not a record of work;
    /// tool rows, an interruption and an expired permission are, and keep the message.
    pub fn on_turn_end(&mut self, key: &ThreadKey) -> StickyAction {
        self.closed.insert(key.clone());
        if self.prose_only(key) {
            return self.take_down(key);
        }
        StickyAction::Keep
    }

    /// A PostToolUse with the same tool_use_id replaces the PreToolUse ◌ row with •/×/🚫.
    pub fn upsert_tool(
        &mut self,
        key: &ThreadKey,
        tool_use_id: &str,
        name: &str,
        summary: &str,
        status: ToolStatus,
        agent: &AgentRef,
        input: &serde_json::Value,
    ) {
        if Self::is_denied(name) {
            return; // noise and our own tools never become rows — a board invariant, not a caller discipline
        }
        if !self.open_after_answer(key, true) {
            return;
        }
        // The diff **can only be built here** (the progress message does not keep the input). Only
        // for editing tools that are done. Showing it while running (◌) would present unapplied changes as "changed"
        let diff = (status == ToolStatus::Done && EDIT_TOOLS.contains(&name))
            .then(|| render_edit_diff(name, input))
            .flatten();
        let s = self.stickies.entry(key.clone()).or_default();
        let found = s
            .items
            .iter_mut()
            .find(|i| matches!(i, RenderItem::Tool { id, .. } if id == tool_use_id));
        match found {
            Some(RenderItem::Tool {
                status: cur,
                agent: cur_agent,
                diff: cur_diff,
                ..
            }) => {
                *cur = status;
                // The PostToolUse diff lands later on the row created at PreToolUse
                if diff.is_some() {
                    *cur_diff = diff;
                }
                // At PreToolUse we do not yet know "which subagent it started". It first appears at
                // PostToolUse, so **only take values that arrive later** (never erase a value we already know)
                if agent.spawned_agent_id.is_some() {
                    cur_agent.spawned_agent_id = agent.spawned_agent_id.clone();
                }
                if agent.launched_name.is_some() {
                    cur_agent.launched_name = agent.launched_name.clone();
                }
            }
            _ => {
                // Held narration introduced this tool: it goes above it
                let held = std::mem::take(&mut s.held);
                s.items.extend(held.into_iter().map(|text| RenderItem::Narration { text }));
                s.items.push(RenderItem::Tool {
                    id: tool_use_id.to_string(),
                    name: name.to_string(),
                    summary: summary.to_string(),
                    status,
                    agent: agent.clone(),
                    diff,
                });
            }
        }
        s.dirty = true;
    }

    /// Add one line of narration that became final (accumulating deltas is the caller's job).
    pub fn push_narration(&mut self, key: &ThreadKey, text: &str) {
        // Straggling text after the turn ended is addressed to the terminal -- not kept either,
        // or it would sit in the buffer until the thread speaks again
        if self.closed.contains(key) {
            return;
        }
        // Narration right after the answer is **dropped**. It is the agent summing up what it just
        // replied, for its terminal: it used to be kept and drawn above the next tool, which put the
        // reply's own words a second time under the reply. Narration after a real tool has opened a
        // new progress message is held until another tool follows it (`Sticky::after_answer`)
        if self.settled.get(key) == Some(&true) {
            return;
        }
        if !self.open_after_answer(key, false) {
            return;
        }
        let s = self.stickies.entry(key.clone()).or_default();
        if s.after_answer {
            s.held.push(text.to_string());
            return;
        }
        s.items.push(RenderItem::Narration {
            text: text.to_string(),
        });
        s.dirty = true;
    }

    /// A round cut off by stop. Add one closing line and go silent there — unlike settle,
    /// the progress message stays (the progress until the cut is the record). It resumes at the next `on_turn_start`.
    /// A permission prompt expired without being pressed.
    ///
    /// **The stalled tool row is left alone** (stays ◌). Dropping it to ⚠️ with a separate upsert
    /// **duplicates the row** — the perm frame's tool_use_id does not always match the key
    /// of the PreToolUse row.
    /// Only one indented note line is added.
    pub fn on_perm_timeout(&mut self, key: &ThreadKey) {
        if self.settled(key) {
            return;
        }
        let s = self.stickies.entry(key.clone()).or_default();
        s.perm_timed_out = true;
        s.dirty = true;
    }

    /// Deny was pressed. Mark **that tool's row** 🚫 (a separate path from expiry;
    /// no note line). Does nothing if the row cannot be found.
    pub fn on_perm_denied(&mut self, key: &ThreadKey, tool_use_id: &str) {
        if self.settled(key) || tool_use_id.is_empty() {
            return;
        }
        let Some(s) = self.stickies.get_mut(key) else {
            return;
        };
        for it in s.items.iter_mut() {
            if let RenderItem::Tool { id, status, .. } = it
                && id == tool_use_id
            {
                *status = ToolStatus::Deny;
                s.dirty = true;
                return;
            }
        }
    }

    pub fn on_interrupted(&mut self, key: &ThreadKey) {
        if self.settled(key) {
            return;
        }
        let s = self.stickies.entry(key.clone()).or_default();
        s.items.push(RenderItem::Interrupted);
        s.dirty = true;
        // A round silenced by interruption — later progress does not open a new progress message
        self.settled.insert(key.clone(), false);
    }

    /// Remember the ts that was posted (updates from then on).
    /// Returns `Delete` when the round ended holding only prose while this post was out
    /// (see `on_turn_end`): the message that just landed is taken down again.
    pub fn set_posted(&mut self, key: &ThreadKey, ts: &str) -> StickyAction {
        if self.stickies.get(key).is_some_and(|s| s.discard) {
            self.stickies.remove(key);
            return StickyAction::Delete(ts.to_string());
        }
        let s = self.stickies.entry(key.clone()).or_default();
        s.posted_ts = Some(ts.to_string());
        s.posting = false;
        StickyAction::Keep
    }

    /// The first post did not land. Let the next flush try again.
    pub fn post_failed(&mut self, key: &ThreadKey) {
        if let Some(s) = self.stickies.get_mut(key) {
            s.posting = false;
            s.dirty = true;
        }
    }

    /// ts of the **progress message currently shown** in this thread. Used to tell whether
    /// the message a stop emoji was added to is the progress message.
    pub fn sticky_ts(&self, key: &ThreadKey) -> Option<String> {
        self.stickies.get(key).and_then(|s| s.posted_ts.clone())
    }

    /// Return the progress messages that need redrawing as (key, posted ts, body).
    /// **Nothing is returned for a thread within 1 second of the last one** — protects Slack's edit rate.
    pub fn take_dirty(&mut self, now_ms: u64) -> Vec<(ThreadKey, Option<String>, serde_json::Value)> {
        let mut out = Vec::new();
        for (key, s) in self.stickies.iter_mut() {
            if !s.dirty
                || s.posting
                || s.last_flush_ms
                    .is_some_and(|t| now_ms.saturating_sub(t) < 1000)
            {
                continue;
            }
            s.dirty = false;
            s.posting = s.posted_ts.is_none();
            s.last_flush_ms = Some(now_ms);
            // In the language of the thread it is posted in
            out.push((key.clone(), s.posted_ts.clone(), Self::draw_own(&s.items, s.perm_timed_out, key)));
        }
        out
    }

    /// Final render at settle. Ignores the throttle and returns once (called right before settle).
    /// Without it, a progress message whose last PostToolUse settled within 1 second stays at `◌`.
    /// The progress message of `key` as it stands, drawn in `lang`, for a copy of it posted in a thread
    /// that speaks `lang`. **What the agent wrote between steps in another language is left out**
    /// (`foreign` = some was): the copy is read in that thread, and agentgw cannot translate it. Text
    /// whose language cannot be told (code, a tool name, a short line) stays. `None` when the thread has
    /// no progress message.
    pub fn blocks_in(&self, key: &ThreadKey, lang: crate::i18n::Lang, foreign: impl Fn(&str) -> bool) -> Option<(serde_json::Value, bool)> {
        let s = self.stickies.get(key)?;
        let (kept, dropped) = Self::without_foreign(&s.items, foreign);
        Some((crate::i18n::with(lang, || Self::capped(Self::blocks_of(&kept, s.perm_timed_out))), dropped))
    }

    /// `items` without the agent's words whose language `foreign` says is not the thread's; `true` when
    /// some were left out.
    fn without_foreign(items: &[RenderItem], foreign: impl Fn(&str) -> bool) -> (Vec<RenderItem>, bool) {
        let kept: Vec<RenderItem> =
            items.iter().filter(|it| !matches!(it, RenderItem::Narration { text } if foreign(text))).cloned().collect();
        let dropped = kept.len() < items.len();
        (kept, dropped)
    }

    /// The progress message for its own thread, drawn whole in `lang` each time: what the agent wrote
    /// in another language (before the people there changed language, say) is left out, with a line
    /// saying so, so **one post never mixes two languages**.
    /// Only a thread whose language is on record has words left out: one nobody has said anything of
    /// yet keeps all it has.
    fn draw_own(items: &[RenderItem], perm_timed_out: bool, key: &ThreadKey) -> serde_json::Value {
        let lang = crate::bridge::thread_lang::current_key(key);
        let known = match key.split() {
            (ch, Some(ts)) => crate::bridge::thread_lang::recorded(&ch, &ts).is_some(),
            _ => false,
        };
        let (kept, dropped) = Self::without_foreign(items, |t| {
            known && crate::bridge::thread_lang::main_language(t).is_some_and(|l| l != lang)
        });
        crate::i18n::with(lang, || {
            let mut blocks = Self::blocks_of(&kept, perm_timed_out);
            if dropped {
                blocks.push(Self::markdown_block(&crate::t!(
                    "(What was written here in another language is left out)",
                    "(ほかの言語で書かれた文は省きました)"
                )));
            }
            Self::capped(blocks)
        })
    }

    pub fn take_final(&mut self, key: &ThreadKey) -> Option<(Option<String>, serde_json::Value)> {
        let s = self.stickies.get_mut(key)?;
        if !s.dirty {
            return None;
        }
        // A first post is still out. Posting now would open a second message, so leave it dirty:
        // the flush that follows the ts coming back draws this same final state as an update
        if s.posting {
            return None;
        }
        // Prose alone is never a final picture: the answer that follows takes it down. Drawn here
        // first, a message not yet out would land after the take-down and stay
        if self.prose_only(key) {
            return None;
        }
        let s = self.stickies.get_mut(key)?;
        s.dirty = false;
        // Like `take_dirty`: a first post is out from here, so a take-down waits for its ts
        s.posting = s.posted_ts.is_none();
        Some((s.posted_ts.clone(), Self::draw_own(&s.items, s.perm_timed_out, key)))
    }

    /// Slack takes at most 50 blocks in one message. Finished rows fold into a card, so a turn
    /// only reaches that with a long run of diffs and narration — drop the oldest and say so.
    fn capped(mut blocks: Vec<serde_json::Value>) -> serde_json::Value {
        const MAX: usize = 50;
        if blocks.len() > MAX {
            let dropped = blocks.len() - (MAX - 1);
            blocks.drain(..dropped);
            blocks.insert(
                0,
                Self::markdown_block(&crate::t!(
                    "…({} earlier rows)",
                    "…(前の{}行)",
                    dropped
                )),
            );
        }
        serde_json::Value::Array(blocks)
    }

    /// Settle the round. If it replied, the progress message stays as a record. If it went silent (no_reply)
    /// or only reacted, the progress looks like "the bot talking to itself", so delete it.
    /// Either way tracking ends — so the flush loop does not bring back a deleted message.
    pub fn settle(&mut self, key: &ThreadKey, kind: &str) -> StickyAction {
        // Only answered rounds allow a new progress message for follow-up progress
        let answered_with_text = !matches!(kind, "no_reply" | "react");
        self.settled.insert(key.clone(), answered_with_text);
        // Silence takes the message down whatever it holds; an answer keeps the tool rows as a
        // record, but never a message holding the agent's prose alone
        if !answered_with_text || self.prose_only(key) {
            return self.take_down(key);
        }
        self.stickies.remove(key);
        StickyAction::Keep
    }

    /// Nothing in the message but the agent's prose (no tool row, interruption or expired permission).
    fn prose_only(&self, key: &ThreadKey) -> bool {
        self.stickies.get(key).is_some_and(|s| {
            !s.perm_timed_out
                && !s.items.is_empty()
                && s.items.iter().all(|i| matches!(i, RenderItem::Narration { .. }))
        })
    }

    /// Stop tracking the message and take it down. A first post still out is marked instead and
    /// deleted when its ts comes back (`set_posted`) — removed now, the late ts would put it back.
    fn take_down(&mut self, key: &ThreadKey) -> StickyAction {
        if let Some(s) = self.stickies.get_mut(key)
            && s.posting
        {
            s.discard = true;
            s.dirty = false;
            return StickyAction::Keep;
        }
        match self.stickies.remove(key).and_then(|s| s.posted_ts) {
            Some(ts) => StickyAction::Delete(ts),
            None => StickyAction::Keep,
        }
    }

    /// Tools not shown in the progress message (noise and our own tools).
    /// Cuts a line to `room` characters with `…`. The narration is the agent's own prose and can
    /// run long; the rows around it are built from tool input and are cut where they are made.
    pub fn clip(line: &str, room: usize) -> String {
        if line.chars().count() <= room {
            return line.to_string();
        }
        line.chars().take(room.saturating_sub(1)).chain(['…']).collect()
    }

    pub fn is_denied(name: &str) -> bool {
        matches!(
            name,
            "TodoWrite"
                | "ToolSearch"
                | "advisor"
                // Booking the agent's own next look is not work in the thread. An agent that checks
                // back every minute calls one right after each reply, and it opened a progress
                // message under every answer
                | "ScheduleWakeup"
                | "CronCreate"
                | "CronDelete"
                | "CronList"
        ) || name.starts_with("mcp__agentgw__")
    }

    /// The most prominent argument of the tool input, on one line.
    /// **Kept whole.** It used to be flattened onto one line, stripped of backquotes and cut at a
    /// hundred characters, because it went into Slack inline code where a newline or a stray ` broke
    /// the run. It now rides a `rich_text` box, which is not read as mrkdwn: a heredoc arrives with
    /// its line breaks and its quoting intact. The folded card cuts its own rows (first line only).
    pub fn summarize(name: &str, input: &serde_json::Value) -> String {
        let get = |k: &str| {
            input
                .get(k)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        };
        let raw = match name {
            "Bash" => get("command"),
            // NotebookEdit has no file_path
            "Edit" | "Write" | "Read" | "NotebookEdit" => {
                get("file_path").or_else(|| get("notebook_path"))
            }
            "WebFetch" | "WebSearch" => get("url").or_else(|| get("query")),
            "Skill" => get("skill"),
            "Agent" => get("description"),
            _ => [
                "command",
                "file_path",
                "url",
                "query",
                "description",
                "pattern",
                "path",
            ]
            .iter()
            .find_map(|k| get(k)),
        };
        raw.unwrap_or_default().to_string()
    }

    /// A Bash command with a leading `cd <cwd> &&` (or `;`) dropped when `<cwd>` is the folder the
    /// session already runs in — agents prefix nearly every command with it, and it says nothing.
    /// A `cd` anywhere else is kept: there it is the point.
    pub fn strip_cd_cwd<'a>(command: &'a str, cwd: &str) -> &'a str {
        let cwd = cwd.trim_end_matches('/');
        let Some(rest) = command.trim_start().strip_prefix("cd") else {
            return command;
        };
        let after = rest.trim_start();
        if cwd.is_empty() || after.len() == rest.len() {
            return command;
        }
        let (dir, tail) = match after.chars().next() {
            Some(q @ ('"' | '\'')) => match after[1..].find(q) {
                Some(end) => (&after[1..1 + end], &after[2 + end..]),
                None => return command,
            },
            _ => after.split_at(after.find(char::is_whitespace).unwrap_or(after.len())),
        };
        if dir.trim_end_matches('/') != cwd {
            return command;
        }
        let tail = tail.trim_start();
        match tail.strip_prefix("&&").or_else(|| tail.strip_prefix(';')) {
            Some(cmd) if !cmd.trim().is_empty() => cmd.trim_start(),
            _ => command,
        }
    }

    /// Whether the tool may be folded (Read / Grep / Glob / Bash).
    pub fn is_foldable(name: &str) -> bool {
        FOLD_READ.contains(&name) || FOLD_SEARCH.contains(&name) || name == "Bash"
    }

    /// Bash rows that ran a `grep`-like command count as "Searched for N patterns",
    /// not "Ran N commands". Agent sessions have no Grep/Glob tools, so
    /// code search actually runs as `grep`/`rg` through Bash.
    ///
    /// Judged by **the command launched** (the first token, skipping leading `VAR=val`, absolute paths reduced to the base name).
    /// grep used as a pipe **filter** (`ps ax | grep x`) is not counted because the main command is ps.
    pub fn bash_is_search(command: &str) -> bool {
        const SEARCH_CMDS: [&str; 7] = ["grep", "egrep", "fgrep", "rg", "ripgrep", "ag", "ack"];
        let mut s = command.trim();
        // Drop a leading `LC_ALL=C ` and the like
        while let Some((head, rest)) = s.split_once(char::is_whitespace) {
            let is_assign = head.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || c == '_')
            });
            if !is_assign {
                break;
            }
            s = rest.trim_start();
        }
        let mut tokens = s.split_whitespace();
        let Some(first) = tokens.next() else {
            return false;
        };
        let base = first.rsplit('/').next().unwrap_or(first);
        SEARCH_CMDS.contains(&base) || (base == "git" && tokens.next() == Some("grep"))
    }

    /// Breakdown of the tools a subagent ran. Shown in the heading of the folded
    /// section so "what this agent did" is visible at a glance. **Every status is counted**, so
    /// the parts add up to the total. Anything outside the categories is grouped by tool name ("WebFetch 2").
    ///
    /// Takes `(tool name, summary)`. The Bash check uses only the first token, so
    /// a summary already clipped to SUMMARY_MAX chars is enough.
    pub fn tool_breakdown(items: &[(&str, &str)]) -> String {
        let (mut reads, mut searches, mut cmds, mut edits) = (0usize, 0usize, 0usize, 0usize);
        // Keep order of appearance (with a HashMap the order of "WebFetch 2, Skill 1" is unstable)
        let mut other: Vec<(String, usize)> = Vec::new();
        for (name, summary) in items {
            if *name == "Read" {
                reads += 1;
            } else if FOLD_SEARCH.contains(name) {
                searches += 1;
            } else if *name == "Bash" {
                if Self::bash_is_search(summary) {
                    searches += 1;
                } else {
                    cmds += 1;
                }
            } else if EDIT_TOOLS.contains(name) {
                edits += 1;
            } else {
                match other.iter_mut().find(|(n, _)| n == name) {
                    Some((_, c)) => *c += 1,
                    None => other.push(((*name).to_string(), 1)),
                }
            }
        }
        let mut parts: Vec<String> = Vec::new();
        let s = |n: usize| if n == 1 { "" } else { "s" };
        if reads > 0 {
            parts.push({ let pl = s(reads); crate::t!("Read {reads} file{pl}", "ファイルを {reads} 件読んだ{pl:.0}") });
        }
        if searches > 0 {
            parts.push({ let pl = s(searches); crate::t!("Searched for {searches} pattern{pl}", "{searches} 件を検索した{pl:.0}") });
        }
        if cmds > 0 {
            parts.push({ let pl = s(cmds); crate::t!("Ran {cmds} command{pl}", "コマンドを {cmds} 件実行した{pl:.0}") });
        }
        if edits > 0 {
            parts.push({ let pl = s(edits); crate::t!("Edited {edits} file{pl}", "ファイルを {edits} 件編集した{pl:.0}") });
        }
        for (name, n) in other {
            parts.push(crate::t!("{name} {n}", "{name} {n} 回"));
        }
        parts.join(&crate::t!(", ", "、"))
    }


    /// Build the lines to show (up to folding). Splitting into pages comes after this.
    // ── Block Kit ─────────────────────────────────────────────────────────────────────
    // The progress message goes out as blocks, not as one long string. Slack does the folding
    // (`task_card` closes to `✓ <title> ›`) and the running row stays open (`section` + a fence).
    // Measured against Slack on 2026-09-26: a card folds whatever it is given -- `details` and
    // `output` alike -- and `hide_title` does not open it, so the running row must not be a card.

    /// Mark for one row inside a folded card. A card carries a single `status`, so the rows
    /// inside it keep the glyphs the progress message has always used.
    fn child_mark(status: ToolStatus) -> &'static str {
        match status {
            // `rich_text` is not read as mrkdwn, so U+2022 survives here (inside a `markdown`
            // block Slack rewrites it to `-`).
            ToolStatus::Done => "•",
            ToolStatus::Error => "×",
            ToolStatus::Deny => "🚫",
            ToolStatus::Pending => "◌",
        }
    }

    /// One run of text inside a `rich_text` section. `code` puts it in an inline code chip.
    fn run(text: &str, code: bool) -> serde_json::Value {
        let mut v = json!({"type": "text", "text": text});
        if code {
            v["style"] = json!({"code": true});
        }
        v
    }

    /// The rows inside a folded card: one line each, the summary as a code chip.
    /// **Only the first line** of a multi-line summary, closed with `…` — a chip that spans lines
    /// breaks into one chip per line and the column stops lining up (seen on screen).
    fn card_children(rows: &[(ToolStatus, &str, &str)]) -> serde_json::Value {
        let mut els = Vec::new();
        for (i, (status, name, summary)) in rows.iter().enumerate() {
            if i > 0 {
                els.push(Self::run("\n", false));
            }
            els.push(Self::run(&format!("{}  ", Self::child_mark(*status)), false));
            // The command speaks for itself, so a Bash row shows only the command. Every other
            // tool keeps its name — `/a.rs` alone does not say whether it was read or written.
            if summary.is_empty() || *name != "Bash" {
                els.push(Self::run(&format!("{name} "), false));
            }
            if !summary.is_empty() {
                els.push(Self::run(&Self::one_line(summary), true));
            }
        }
        json!({"type": "rich_text", "elements": [{"type": "rich_text_section", "elements": els}]})
    }

    /// One row of a folded card: the summary's lines **joined with a space**, then cut.
    /// A chip that spans lines breaks into one chip per line and the column stops lining up, so the
    /// lines are joined — keeping only the first would show nothing of a command that opens with a
    /// short line (`cd dir &&`, `python3 - <<'EOF'`).
    fn one_line(summary: &str) -> String {
        let joined = summary
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let cut = joined.chars().count() > SUMMARY_MAX;
        let mut out: String = joined.chars().take(SUMMARY_MAX).collect();
        if cut {
            out.push_str(" …");
        }
        out
    }

    /// A folded group. `task_id` must be unique **within the message** — a duplicate makes Slack
    /// reject the whole update, and the progress message then freezes with no sign of why.
    fn task_card(
        task_id: &str,
        title: &str,
        running: bool,
        children: serde_json::Value,
    ) -> serde_json::Value {
        json!({
            "type": "task_card",
            "task_id": task_id,
            "title": title,
            // The card carries the turn, not the rows inside it: while anything is still running
            // Slack spins its own mark on the card, which is the one the eye goes to.
            "status": if running { "in_progress" } else { "complete" },
            "details": children,
        })
    }

    /// The row that is running now. **A `section`, not a card**: a card folds shut, and what the
    /// agent is doing right now has to stay readable. Long bodies stop at Slack's own cut
    /// (5 lines or 300 characters) and the rest goes behind Show more.
    fn running_block(name: &str, summary: &str) -> serde_json::Value {
        let text = match (summary.is_empty(), name) {
            (true, _) => format!("*◌ {name}*"),
            // A command gets the box: it is long, and its line breaks and quoting have to survive.
            // Anything else is one line — a path in a box reads like an excerpt of a file.
            (false, "Bash") => format!("*◌ {name}*\n```\n{summary}\n```"),
            _ => format!("*◌ {name}* `{summary}`"),
        };
        json!({"type": "section", "text": {"type": "mrkdwn", "text": text}})
    }

    /// A line that is not a tool row (narration, the interruption notice, an expired permission
    /// wait) and the rows that carry a diff. **A `markdown` block** — that is the only block that
    /// paints a ```diff fence red and green.
    fn markdown_block(text: &str) -> serde_json::Value {
        json!({"type": "markdown", "text": text})
    }

    /// Groups a subagent's rows under its agent id, in the order the agents first appear.
    fn agent_groups(items: &[RenderItem]) -> Vec<(String, String, Vec<&RenderItem>)> {
        let mut groups: Vec<(String, String, Vec<&RenderItem>)> = Vec::new();
        for it in items {
            let RenderItem::Tool { agent, .. } = it else {
                continue;
            };
            let Some(id) = agent.agent_id.as_deref() else {
                continue;
            };
            match groups.iter_mut().find(|(gid, _, _)| gid == id) {
                Some((_, _, v)) => v.push(it),
                None => groups.push((
                    id.to_string(),
                    agent
                        .agent_type
                        .clone()
                        .unwrap_or_else(|| "subagent".to_string()),
                    vec![it],
                )),
            }
        }
        groups
    }

    /// The group an `Agent` row started, if it has arrived and is not drawn yet.
    fn linked_group(
        groups: &[(String, String, Vec<&RenderItem>)],
        rendered: &[String],
        agent: &AgentRef,
    ) -> Option<String> {
        agent
            .spawned_agent_id
            .as_deref()
            .filter(|id| {
                groups.iter().any(|(gid, _, _)| gid == id) && !rendered.iter().any(|r| r == id)
            })
            .map(str::to_string)
            .or_else(|| {
                let nm = agent.launched_name.as_deref()?;
                groups
                    .iter()
                    .find(|(gid, ty, _)| ty == nm && !rendered.iter().any(|r| r == gid))
                    .map(|(gid, _, _)| gid.clone())
            })
    }

    /// A subagent's rows, as the tuples a card's children are built from.
    fn agent_children<'a>(rows: &[&'a RenderItem]) -> Vec<(ToolStatus, &'a str, &'a str)> {
        rows.iter()
            .filter_map(|it| match it {
                RenderItem::Tool {
                    name,
                    summary,
                    status,
                    ..
                } => Some((*status, name.as_str(), summary.as_str())),
                _ => None,
            })
            .collect()
    }

    /// The progress message as Block Kit.
    ///
    /// Three layers, in the order they were decided against the real client:
    /// finished rows fold into a `task_card`; a row that carries a diff stays out of the card in a
    /// `markdown` block so the fence keeps its red and green; the running row is a `section`.
    fn blocks_of(items: &[RenderItem], perm_timed_out: bool) -> Vec<serde_json::Value> {
        let groups = Self::agent_groups(items);
        // The turn is still going while any row is running. The folded card wears that, so the
        // spinner sits on the line the eye lands on instead of on a row that has already finished.
        let running = items.iter().any(|it| {
            matches!(
                it,
                RenderItem::Tool {
                    status: ToolStatus::Pending,
                    ..
                }
            )
        });
        let mut rendered_agents: Vec<String> = Vec::new();
        let mut blocks: Vec<serde_json::Value> = Vec::new();
        // (status, tool name, summary) of the finished rows waiting to be folded into one card,
        // with the id of the first of them — the card's `task_id`.
        let mut fold: Vec<(ToolStatus, String, String)> = Vec::new();
        let mut fold_id = String::new();

        fn flush(
            fold: &mut Vec<(ToolStatus, String, String)>,
            fold_id: &mut String,
            blocks: &mut Vec<serde_json::Value>,
        ) {
            if fold.is_empty() {
                return;
            }
            let rows: Vec<(ToolStatus, &str, &str)> = fold
                .iter()
                .map(|(s, n, m)| (*s, n.as_str(), m.as_str()))
                .collect();
            let pairs: Vec<(&str, &str)> = rows.iter().map(|(_, n, m)| (*n, *m)).collect();
            let failed = fold.iter().filter(|(s, ..)| *s == ToolStatus::Error).count();
            let denied = fold.iter().filter(|(s, ..)| *s == ToolStatus::Deny).count();
            let mut title = StickyBoard::tool_breakdown(&pairs);
            // Only when something went wrong — so trouble shows without opening the card.
            let mut trouble = Vec::new();
            if failed > 0 {
                trouble.push(crate::t!("{} failed", "{}件 失敗", failed));
            }
            if denied > 0 {
                trouble.push(crate::t!("{} denied", "{}件 拒否", denied));
            }
            if !trouble.is_empty() {
                title = format!("{title} · {}", trouble.join(", "));
            }
            blocks.push(StickyBoard::task_card(
                &format!("fold-{fold_id}"),
                &title,
                false,
                StickyBoard::card_children(&rows),
            ));
            fold.clear();
            fold_id.clear();
        }

        for it in items {
            match it {
                // A subagent's rows are drawn once, as that agent's own card.
                RenderItem::Tool { agent, .. } if agent.agent_id.is_some() => {
                    let id = agent.agent_id.clone().unwrap_or_default();
                    if rendered_agents.iter().any(|r| *r == id) {
                        continue;
                    }
                    rendered_agents.push(id.clone());
                    if let Some((_, ty, rows)) = groups.iter().find(|(gid, _, _)| *gid == id) {
                        flush(&mut fold, &mut fold_id, &mut blocks);
                        let children = Self::agent_children(rows);
                        let pairs: Vec<(&str, &str)> =
                            children.iter().map(|(_, n, m)| (*n, *m)).collect();
                        blocks.push(Self::task_card(
                            &format!("agent-{id}"),
                            &format!("{ty} · {}", Self::tool_breakdown(&pairs)),
                            false,
                            Self::card_children(&children),
                        ));
                    }
                }
                // An `Agent` row and the subagent it started are one card: the row names what was
                // asked for, the group says what the agent did. Linked by id, or by launch name
                // when the agent lives in another id space (background / teammate).
                RenderItem::Tool {
                    name, summary, agent, ..
                } if (name == "Agent" || name == "Task")
                    && Self::linked_group(&groups, &rendered_agents, agent).is_some() =>
                {
                    let id = Self::linked_group(&groups, &rendered_agents, agent)
                        .unwrap_or_default();
                    rendered_agents.push(id.clone());
                    if let Some((_, ty, rows)) = groups.iter().find(|(gid, _, _)| *gid == id) {
                        flush(&mut fold, &mut fold_id, &mut blocks);
                        let children = Self::agent_children(rows);
                        let pairs: Vec<(&str, &str)> =
                            children.iter().map(|(_, n, m)| (*n, *m)).collect();
                        blocks.push(Self::task_card(
                            &format!("agent-{id}"),
                            &format!("{name} {summary} · {ty} · {}", Self::tool_breakdown(&pairs)),
                            false,
                            Self::card_children(&children),
                        ));
                    }
                }
                RenderItem::Tool {
                    id,
                    name,
                    summary,
                    status,
                    diff,
                    ..
                } => {
                    match (status, diff) {
                        // Still running: out of the card, so it stays readable.
                        (ToolStatus::Pending, _) => {
                            flush(&mut fold, &mut fold_id, &mut blocks);
                            blocks.push(Self::running_block(name, summary));
                        }
                        // Finished with a diff: its own markdown block, which is the only block
                        // that paints the fence.
                        (_, Some(d)) => {
                            flush(&mut fold, &mut fold_id, &mut blocks);
                            blocks.push(Self::markdown_block(&format!(
                                "{}{} {name} `{summary}`{d}",
                                INDENT_GUARD,
                                Self::child_mark(*status),
                                d = d
                            )));
                        }
                        _ => {
                            if fold.is_empty() {
                                fold_id = id.clone();
                            }
                            fold.push((*status, name.clone(), summary.clone()));
                        }
                    }
                }
                RenderItem::Narration { text } => {
                    flush(&mut fold, &mut fold_id, &mut blocks);
                    blocks.push(Self::markdown_block(&format!("{NARR_GLYPH} {text}")));
                }
                RenderItem::Interrupted => {
                    flush(&mut fold, &mut fold_id, &mut blocks);
                    blocks.push(Self::markdown_block(&interrupted_notice()));
                }
            }
        }
        flush(&mut fold, &mut fold_id, &mut blocks);
        // **Only the newest card carries the turn.** Every card above it holds rows that are
        // finished and done with; spinning all of them said the whole history was still running.
        if running
            && let Some(last) = blocks
                .iter_mut()
                .rev()
                .find(|b| b["type"] == "task_card")
        {
            last["status"] = json!("in_progress");
        }
        if perm_timed_out {
            blocks.push(Self::markdown_block(&perm_timeout_line()));
        }
        blocks
    }


}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text a person sees, pulled back out of the blocks so a test can assert on it.
    /// A card contributes its title and then its rows, one per line.
    fn text_of(blocks: &serde_json::Value) -> String {
        fn runs(v: &serde_json::Value, out: &mut String) {
            match v {
                serde_json::Value::Array(a) => a.iter().for_each(|x| runs(x, out)),
                serde_json::Value::Object(o) => {
                    if o.get("type").and_then(|t| t.as_str()) == Some("text")
                        && let Some(t) = o.get("text").and_then(|t| t.as_str())
                    {
                        out.push_str(t);
                        return;
                    }
                    for k in ["elements", "details", "output"] {
                        if let Some(x) = o.get(k) {
                            runs(x, out);
                        }
                    }
                }
                _ => {}
            }
        }
        let mut out = String::new();
        for b in blocks.as_array().map(|a| a.as_slice()).unwrap_or_default() {
            match b.get("type").and_then(|t| t.as_str()) {
                Some("task_card") => {
                    out.push_str(b.get("title").and_then(|t| t.as_str()).unwrap_or_default());
                    out.push('\n');
                    let mut rows = String::new();
                    runs(b, &mut rows);
                    out.push_str(&rows);
                }
                Some("section") => out.push_str(
                    b.get("text")
                        .and_then(|t| t.get("text"))
                        .and_then(|t| t.as_str())
                        .unwrap_or_default(),
                ),
                _ => out.push_str(b.get("text").and_then(|t| t.as_str()).unwrap_or_default()),
            }
            out.push('\n');
        }
        out.truncate(out.trim_end_matches('\n').len());
        out
    }

    impl StickyBoard {
        /// For tests — a main agent row in the default thread `k`.
        fn tool(&mut self, tool_use_id: &str, name: &str, summary: &str, status: ToolStatus) {
            self.tool_at(&ThreadKey::parse("k"), tool_use_id, name, summary, status);
        }

        /// For tests — a main agent row in the given thread.
        fn tool_at(&mut self, key: &ThreadKey, tool_use_id: &str, name: &str, summary: &str, status: ToolStatus) {
            self.upsert_tool_t(key, tool_use_id, name, summary, status, &AgentRef::default());
        }

        /// For tests — a row that needs no diff (input is not read).
        fn upsert_tool_t(
            &mut self,
            key: &ThreadKey,
            tool_use_id: &str,
            name: &str,
            summary: &str,
            status: ToolStatus,
            agent: &AgentRef,
        ) {
            self.upsert_tool(
                key,
                tool_use_id,
                name,
                summary,
                status,
                agent,
                &serde_json::Value::Null,
            );
        }
    }

    #[test]
    fn a_bash_row_that_is_really_a_search_counts_as_one() {
        for (command, is_search) in [
            // Plain search commands
            ("grep -rn foo src/", true),
            ("rg --hidden pattern", true),
            ("git grep TODO", true),
            // Leading environment variable assignments are skipped
            ("LC_ALL=C grep x file", true),
            ("A=1 B=2 rg x", true),
            // Absolute paths are judged by their base name
            ("/usr/bin/grep x file", true),
            // grep used as a pipe **filter** is not a search (the main command is ps)
            ("ps ax | grep x", false),
            ("cargo test", false),
            ("", false),
            // Other git subcommands are not searches
            ("git log --oneline", false),
        ] {
            assert_eq!(StickyBoard::bash_is_search(command), is_search, "{command:?}");
        }
    }

    /// Show what changed as a git-style diff: counts, context folding,
    /// and fence neutralizing.
    #[test]
    fn edit_diff_renders_git_style_hunks_with_counts() {
        let old = (1..=12)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new = old.replace("line1\n", "LINE1\n");
        let d = render_edit_diff(
            "Edit",
            &serde_json::json!({"old_string": old, "new_string": new}),
        )
        .unwrap();
        assert!(d.starts_with(" (+1 -1)\n```diff\n"), "{d}");
        assert!(d.contains("-line1\n+LINE1\n line2"), "{d}");
        assert!(d.contains("\n…"), "離れた文脈は … 1行に畳む: {d}");
        assert!(d.ends_with("\n```"), "{d}");

        // No change, nothing shown (never paste an empty ```)
        assert!(
            render_edit_diff(
                "Edit",
                &serde_json::json!({"old_string":"x","new_string":"x"})
            )
            .is_none()
        );
        // Write is all additions
        let w = render_edit_diff("Write", &serde_json::json!({"content":"a\nb"})).unwrap();
        assert!(w.starts_with(" (+2 -0)\n"), "{w}");
        // ``` in the content is split with a zero-width space — otherwise our fence closes early
        let f = render_edit_diff("Write", &serde_json::json!({"content":"```"})).unwrap();
        assert!(f.contains("`\u{200b}`\u{200b}`"), "{f}");
        // MultiEdit joins hunks with …
        let m = render_edit_diff(
            "MultiEdit",
            &serde_json::json!({"edits":[
                {"old_string":"a","new_string":"b"},
                {"old_string":"c","new_string":"d"},
            ]}),
        )
        .unwrap();
        assert!(m.starts_with(" (+2 -2)\n"), "{m}");
        assert!(m.contains("-a\n+b\n…\n-c\n+d"), "{m}");
    }

    /// The diff goes **only on done rows in the main session**. Not on running rows, nor in a folded
    /// subagent window (the window stays one line per row by design).
    #[test]
    fn edit_diff_rides_the_main_row_only() {
        let k = ThreadKey::parse("k");
        let input = serde_json::json!({"old_string": "a", "new_string": "b"});

        let mut running = StickyBoard::default();
        running.upsert_tool(
            &k,
            "t1",
            "Edit",
            "/x.rs",
            ToolStatus::Pending,
            &AgentRef::default(),
            &input,
        );
        let body = running.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        assert!(!body.contains("```"), "走行中は出さない: {body}");

        let mut done = StickyBoard::default();
        done.upsert_tool(
            &k,
            "t1",
            "Edit",
            "/x.rs",
            ToolStatus::Done,
            &AgentRef::default(),
            &input,
        );
        let body = done.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        assert!(body.contains("Edit `/x.rs` (+1 -1)"), "{body}");
        assert!(body.contains("```diff\n-a\n+b\n```"), "{body}");

        let mut folded = StickyBoard::default();
        folded.upsert_tool(
            &k,
            "t1",
            "Edit",
            "/x.rs",
            ToolStatus::Done,
            &AgentRef {
                agent_id: Some("A1".into()),
                agent_type: Some("Explore".into()),
                ..Default::default()
            },
            &input,
        );
        let body = folded.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        assert!(!body.contains("```"), "畳んだ窓には持ち込まない: {body}");
    }

    #[test]
    fn an_agent_row_folds_together_with_the_subagent_it_spawned() {
        let mut b = StickyBoard::default();
        // A main-session Agent row (the spawned id arrives with PostToolUse)
        b.upsert_tool_t(
            &ThreadKey::parse("k"),
            "t0",
            "Agent",
            "コードを調べる",
            ToolStatus::Done,
            &AgentRef {
                spawned_agent_id: Some("A1".into()),
                ..Default::default()
            },
        );
        let sub = AgentRef {
            agent_id: Some("A1".into()),
            agent_type: Some("Explore".into()),
            ..Default::default()
        };
        b.upsert_tool_t(
            &ThreadKey::parse("k"),
            "t1",
            "Read",
            "/a.rs",
            ToolStatus::Done,
            &sub,
        );
        let body = b.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        // The heading is the Agent row, but its leading • is replaced by ▾
        assert!(
            body.contains("Agent コードを調べる · Explore · Read 1 file"),
            "{body}"
        );
        // A standalone ▾ Explore heading does **not** appear (never shown twice)
        assert_eq!(body.matches("Explore").count(), 1, "{body}");
    }

    #[test]
    fn a_background_agent_joins_by_name_when_the_ids_never_match() {
        // For background/teammate, the id in the Agent result and the id on its tool rows live in different spaces
        // and **will never match**. Link by launch name (tool_input.name) and agent_type.
        // summary (= description) is different from the launch name, so it cannot be used
        let mut b = StickyBoard::default();
        b.upsert_tool_t(
            &ThreadKey::parse("k"),
            "t0",
            "Agent",
            "レビューを頼む", // description (goes into summary) — not the name
            ToolStatus::Done,
            &AgentRef {
                spawned_agent_id: Some("reviewer@session-9".into()),
                launched_name: Some("reviewer".into()), // ← this is what links them
                ..Default::default()
            },
        );
        let sub = AgentRef {
            agent_id: Some("B7".into()),
            agent_type: Some("reviewer".into()),
            ..Default::default()
        };
        b.upsert_tool_t(
            &ThreadKey::parse("k"),
            "t1",
            "Bash",
            "cargo test",
            ToolStatus::Done,
            &sub,
        );
        let body = b.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        assert!(
            body.contains("Agent レビューを頼む · reviewer · Ran 1 command"),
            "{body}"
        );
        assert_eq!(body.matches("reviewer").count(), 1, "{body}");
    }

    #[test]
    fn an_agent_row_without_a_linked_group_renders_as_a_plain_row() {
        // Stays a normal row until the subagent's first tool arrives
        let mut b = StickyBoard::default();
        b.tool("t0", "Agent", "調査", ToolStatus::Pending);
        let body = b.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        assert_eq!(body, "*◌ Agent* `調査`", "{body}");
    }

    #[test]
    fn a_subagents_tools_collapse_into_one_section_with_a_rolling_window() {
        let mut b = StickyBoard::default();
        let sub = AgentRef {
            agent_id: Some("A1".into()),
            agent_type: Some("Explore".into()),
            ..Default::default()
        };
        for (i, f) in ["/a.rs", "/b.rs", "/c.rs"].iter().enumerate() {
            b.upsert_tool_t(
                &ThreadKey::parse("k"),
                &format!("t{i}"),
                "Read",
                f,
                ToolStatus::Done,
                &sub,
            );
        }
        let body = b.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        // Heading is ▾ + agent name + breakdown
        assert!(
            body.contains("Explore · Read 3 files"),
            "{body}"
        );
        // Only the latest 2, indented one level deeper
        assert!(body.contains("/a.rs"), "畳まれるので全部載せる: {body}");
        assert!(body.contains("/b.rs"), "{body}");
        assert!(body.contains("/c.rs"), "{body}");
    }

    #[test]
    fn parallel_subagents_stay_separate() {
        let mut b = StickyBoard::default();
        let a1 = AgentRef {
            agent_id: Some("A1".into()),
            agent_type: Some("Explore".into()),
            ..Default::default()
        };
        let a2 = AgentRef {
            agent_id: Some("A2".into()),
            agent_type: Some("general-purpose".into()),
            ..Default::default()
        };
        b.upsert_tool_t(
            &ThreadKey::parse("k"),
            "t1",
            "Read",
            "/a.rs",
            ToolStatus::Done,
            &a1,
        );
        b.upsert_tool_t(
            &ThreadKey::parse("k"),
            "t2",
            "Bash",
            "cargo test",
            ToolStatus::Done,
            &a2,
        );
        let body = b.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        assert!(body.contains("Explore · Read 1 file"), "{body}");
        assert!(body.contains("general-purpose · Ran 1 command"), "{body}");
    }

    #[test]
    fn a_subagent_section_sits_at_its_first_tools_position() {
        let mut b = StickyBoard::default();
        let sub = AgentRef {
            agent_id: Some("A1".into()),
            agent_type: Some("Explore".into()),
            ..Default::default()
        };
        b.push_narration(&ThreadKey::parse("k"), "先に言うこと");
        b.upsert_tool_t(
            &ThreadKey::parse("k"),
            "t1",
            "Read",
            "/a.rs",
            ToolStatus::Done,
            &sub,
        );
        b.push_narration(&ThreadKey::parse("k"), "後で言うこと");
        let body = b.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        let first = body.find("先に言うこと").unwrap();
        let sect = body.find("Explore").unwrap();
        let last = body.find("後で言うこと").unwrap();
        assert!(
            first < sect && sect < last,
            "到着順のままであるべき: {body}"
        );
    }

    #[test]
    fn a_subagents_rows_are_never_folded_by_the_read_run_rule() {
        // The subagent's rows are already folded in its own section. Do not fold them twice
        let mut b = StickyBoard::default();
        let sub = AgentRef {
            agent_id: Some("A1".into()),
            agent_type: Some("Explore".into()),
            ..Default::default()
        };
        b.upsert_tool_t(
            &ThreadKey::parse("k"),
            "t1",
            "Read",
            "/a.rs",
            ToolStatus::Done,
            &sub,
        );
        b.upsert_tool_t(
            &ThreadKey::parse("k"),
            "t2",
            "Read",
            "/b.rs",
            ToolStatus::Done,
            &sub,
        );
        let body = b.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        assert!(body.contains("Explore · Read 2 files"), "{body}");
        assert!(
            body.contains("/a.rs") && body.contains("/b.rs"),
            "窓は2件: {body}"
        );
        assert!(
            !body.contains("·  Read 2 files"),
            "run 畳みは適用しない: {body}"
        );
    }

    /// Turning a progress event with no tool name (an activity ping) **into a row** splits a run of
    /// consecutive Read/search rows, because a row with an empty name cannot be folded. The board-side gate alone is not enough;
    /// this pins that even one empty-name row breaks folding (a regression that actually happened).
    /// Expiry and Deny are **separate paths**.
    /// Expiry leaves the stalled tool row alone and only adds one note line (dropping it to ⚠️ with a separate upsert
    /// **duplicates the row**, because the perm frame's tool_use_id does not match the Pre row's key).
    /// Deny marks only that row 🚫 and shows no note.
    #[test]
    fn perm_timeout_annotates_without_touching_the_row_and_deny_marks_only_the_row() {
        let k = ThreadKey::parse("k");

        // Expiry: the row stays ◌, with a note below
        let mut timed = StickyBoard::default();
        timed.tool_at(&k, "t1", "Bash", "rm -rf /tmp/x", ToolStatus::Pending);
        timed.on_perm_timeout(&k);
        let (_, out) = timed.take_final(&k).map(|(t, b)| (t, text_of(&b))).expect("付箋が出ていない");
        assert!(out.contains("⚠️ No answer to the permission request — timed out"), "{out}");
        assert!(out.contains("◌ Bash"), "行は触らず ◌ のまま: {out}");
        assert!(!out.contains("🚫"), "満期で行を落としてはいけない: {out}");

        // On expiry the note appears even if the row cannot be found (the key-mismatch case)
        let mut lone = StickyBoard::default();
        lone.on_perm_timeout(&ThreadKey::parse("k2"));
        let (_, out) = lone
            .take_final(&ThreadKey::parse("k2")).map(|(t, b)| (t, text_of(&b)))
            .expect("付箋が出ていない");
        assert!(out.contains("⚠️ No answer to the permission request — timed out"), "{out}");

        // Deny: only that row becomes 🚫. No note
        let mut denied = StickyBoard::default();
        denied.tool_at(&k, "t1", "Bash", "rm -rf /tmp/x", ToolStatus::Pending);
        denied.on_perm_denied(&k, "t1");
        let (_, out) = denied.take_final(&k).map(|(t, b)| (t, text_of(&b))).expect("付箋が出ていない");
        assert!(out.contains("🚫"), "{out}");
        assert!(!out.contains("ツール許可待ちタイムアウト"), "{out}");
    }

    #[test]
    fn a_run_of_finished_reads_folds_into_one_line() {
        let mut b = StickyBoard::default();
        b.tool("t1", "Read", "/a.rs", ToolStatus::Done);
        b.tool("t2", "Read", "/b.rs", ToolStatus::Done);
        b.tool("t3", "Grep", "foo", ToolStatus::Done);
        let body = b.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        assert!(
            body.starts_with("Read 2 files, Searched for 1 pattern"),
            "{body}"
        );
    }

    #[test]
    fn a_lone_finished_row_stays_expanded() {
        // Slack folds the card, so even one finished row rides in it — the title says what was
        // done and the path is one click away.
        let mut b = StickyBoard::default();
        b.tool("t1", "Read", "/a.rs", ToolStatus::Done);
        let body = b.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        assert!(body.starts_with("Read 1 file"), "{body}");
        assert!(body.contains("•  Read /a.rs"), "{body}");
    }

    #[test]
    fn a_running_or_failed_row_is_never_folded() {
        let mut b = StickyBoard::default();
        b.tool("t1", "Read", "/a.rs", ToolStatus::Done);
        b.tool("t2", "Read", "/b.rs", ToolStatus::Pending); // running
        b.tool("t3", "Read", "/c.rs", ToolStatus::Error); // failed
        let body = b.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        // The running row stays out of the card; the finished and the failed ones ride in it
        assert!(body.contains("◌ Read* `/b.rs`"), "{body}");
        assert!(body.contains("•  Read /a.rs"), "{body}");
        assert!(body.contains("×  Read /c.rs"), "{body}");
        assert!(body.contains("1 failed"), "{body}");
    }

    /// Every text a block carries (`text` and `title`, at any depth).
    fn all_texts(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::Object(map) => {
                for (k, x) in map {
                    match x {
                        serde_json::Value::String(s) if k == "text" || k == "title" => out.push(s.clone()),
                        _ => all_texts(x, out),
                    }
                }
            }
            serde_json::Value::Array(a) => a.iter().for_each(|x| all_texts(x, out)),
            _ => {}
        }
    }

    /// The people in a thread switch Japanese → English → Japanese: each redraw of its progress message
    /// is wholly in the language of the moment — agentgw's rows and the agent's words alike (what it
    /// wrote in the other language is left out, with a line) — never the two mixed (OPS-78, case 1).
    #[test]
    fn a_thread_that_switches_language_gets_each_redraw_wholly_in_the_new_one() {
        use crate::i18n::Lang;
        let k = ThreadKey::new("C9", "9.1");
        let mut b = StickyBoard::default();
        b.tool_at(&k, "t1", "Read", "/src/a.rs", ToolStatus::Done);
        b.push_narration(&k, "テストを走らせて、結果を見ます");
        b.tool_at(&k, "t2", "Bash", "cargo test", ToolStatus::Done);
        b.push_narration(&k, "Now I will look at the results and report back");
        b.tool_at(&k, "t3", "Bash", "ls -la", ToolStatus::Pending);
        for (lang, other, kept, line) in [
            (Lang::Ja, Lang::En, "テストを走らせて", "ほかの言語で書かれた文は省きました"),
            (Lang::En, Lang::Ja, "Now I will look", "another language is left out"),
            (Lang::Ja, Lang::En, "テストを走らせて", "ほかの言語で書かれた文は省きました"),
        ] {
            crate::bridge::thread_lang::set("C9", "9.1", lang);
            let blocks = StickyBoard::draw_own(&b.stickies[&k].items, false, &k);
            let mut texts = Vec::new();
            all_texts(&blocks, &mut texts);
            for t in &texts {
                assert_ne!(crate::bridge::thread_lang::main_language(t), Some(other), "{lang:?}: {t}\n{blocks:#}");
            }
            let joined = texts.join("\n");
            assert!(joined.contains(kept) && joined.contains(line), "{lang:?}: {joined}");
            assert!(joined.contains("ls -la"), "commands stay: {joined}");
        }
    }

    #[test]
    fn a_narration_breaks_the_run_in_two() {
        let mut b = StickyBoard::default();
        b.tool("t1", "Read", "/a.rs", ToolStatus::Done);
        b.tool("t2", "Read", "/b.rs", ToolStatus::Done);
        b.push_narration(&ThreadKey::parse("k"), "次を調べます");
        b.tool("t3", "Bash", "cargo test", ToolStatus::Done);
        b.tool("t4", "Bash", "cargo fmt", ToolStatus::Done);
        let body = b.take_dirty(10_000).pop().map(|t| text_of(&t.2)).unwrap();
        assert!(body.contains("Read 2 files"), "{body}");
        assert!(body.contains("● 次を調べます"), "{body}");
        assert!(body.contains("Ran 2 commands"), "{body}");
    }

    #[test]
    fn the_breakdown_groups_by_category_then_falls_back_to_the_tool_name() {
        // Read / search / command / edit in that order, the rest by tool name
        let items = [
            ("Read", "/a.rs"),
            ("Grep", "foo"),
            ("Bash", "rg bar"), // grep-like Bash counts as a search
            ("Bash", "cargo test"),
            ("Edit", "/b.rs"),
            ("Write", "/c.rs"),
            ("WebFetch", "https://x"),
            ("WebFetch", "https://y"),
        ];
        assert_eq!(
            StickyBoard::tool_breakdown(&items),
            "Read 1 file, Searched for 2 patterns, Ran 1 command, Edited 2 files, WebFetch 2"
        );
    }

    #[test]
    fn strip_cd_cwd_drops_only_the_session_folder() {
        for (cmd, want) in [
            ("cd /mnt/dev/x && cargo test", "cargo test"),
            ("cd /mnt/dev/x/ && cargo test", "cargo test"),
            ("cd \"/mnt/dev/x\" ; ls", "ls"),
            ("cd '/mnt/dev/x'&&ls", "ls"),
            ("cd /mnt/dev/y && cargo test", "cd /mnt/dev/y && cargo test"),
            ("cd /mnt/dev/x/src && ls", "cd /mnt/dev/x/src && ls"),
            ("cd /mnt/dev/x", "cd /mnt/dev/x"),
            ("cd /mnt/dev/x && ", "cd /mnt/dev/x && "),
            ("cdx /mnt/dev/x && ls", "cdx /mnt/dev/x && ls"),
            ("cd /mnt/dev/x || exit", "cd /mnt/dev/x || exit"),
        ] {
            assert_eq!(StickyBoard::strip_cd_cwd(cmd, "/mnt/dev/x"), want, "{cmd}");
        }
        assert_eq!(StickyBoard::strip_cd_cwd("cd / && ls", ""), "cd / && ls");
    }

    #[test]
    fn summarize_picks_salient_arg() {
        for (name, input, want) in [
            ("Bash", serde_json::json!({"command": "cargo test"}), "cargo test"),
            ("Read", serde_json::json!({"file_path": "/a/b.rs"}), "/a/b.rs"),
            ("Grep", serde_json::json!({"pattern": "foo"}), "foo"),
            // Kept as typed: rich_text is not mrkdwn, so a backquote and a newline both survive
            ("Bash", serde_json::json!({"command": "a`b`\nc"}), "a`b`\nc"),
        ] {
            assert_eq!(StickyBoard::summarize(name, &input), want);
        }
        // Kept whole: the box shows it all, and the folded card cuts its own rows
        let long = serde_json::json!({"command": "x".repeat(SUMMARY_MAX + 20)});
        assert_eq!(
            StickyBoard::summarize("Bash", &long).chars().count(),
            SUMMARY_MAX + 20
        );
        assert_eq!(
            StickyBoard::one_line(&"x".repeat(SUMMARY_MAX + 20)).chars().count(),
            SUMMARY_MAX + 2,
            "畳んだカードの行は切る"
        );
        assert_eq!(
            StickyBoard::one_line("cd /a &&\n  python3 - <<'EOF'\n\nprint(1)\nEOF"),
            "cd /a && python3 - <<'EOF' print(1) EOF",
            "lines are joined, not dropped"
        );
    }

    #[test]
    fn tool_status_classification() {
        for (event, is_error, text, want) in [
            ("PreToolUse", false, "", ToolStatus::Pending),
            ("PostToolUse", false, "", ToolStatus::Done),
            ("PostToolUse", true, "permission denied", ToolStatus::Deny),
            ("PostToolUse", true, "boom", ToolStatus::Error),
            // A failed call arrives as PostToolUseFailure — it ends the row even if is_error is missing
            ("PostToolUseFailure", false, "no such file", ToolStatus::Error),
            ("PostToolUseFailure", true, "permission denied", ToolStatus::Deny),
            // Refused by the auto mode classifier: whatever its reason says
            ("PermissionDenied", false, "[Undermining Oversight]", ToolStatus::Deny),
        ] {
            assert_eq!(ToolStatus::of(event, is_error, text), want);
        }
    }

    #[test]
    fn denied_tools_never_become_rows() {
        assert!(StickyBoard::is_denied("TodoWrite"));
        assert!(StickyBoard::is_denied("mcp__agentgw__reply"));
        assert!(!StickyBoard::is_denied("Bash"));
        // Even if the caller lets it through, the board does not make it a row
        let mut b = StickyBoard::default();
        b.on_turn_start(&ThreadKey::parse("k"));
        b.tool("t", "TodoWrite", "x", ToolStatus::Done);
        b.tool("t2", "mcp__agentgw__reply", "hi", ToolStatus::Done);
        assert!(
            b.take_dirty(1_000).is_empty(),
            "denied tool must not even dirty the board"
        );
    }

    #[test]
    fn board_upserts_and_settles() {
        let mut b = StickyBoard::default();
        b.on_turn_start(&ThreadKey::parse("k"));
        b.tool("t1", "Bash", "cargo test", ToolStatus::Pending);
        b.tool("t1", "Bash", "cargo test", ToolStatus::Done);
        b.push_narration(&ThreadKey::parse("k"), "ビルドを確認します");
        let dirty = b.take_dirty(10_000);
        assert_eq!(dirty.len(), 1);
        assert!(text_of(&dirty[0].2).contains("cargo test") && text_of(&dirty[0].2).contains("● ビルド"));
        // The first post's ts comes back before anything else may touch it
        b.set_posted(&ThreadKey::parse("k"), "999.0");
        // A re-flush within 1 second is held back by the rate guard
        b.push_narration(&ThreadKey::parse("k"), "続き");
        assert!(b.take_dirty(10_500).is_empty());
        assert_eq!(b.take_dirty(11_100).len(), 1);
        // reply keeps it / no_reply deletes it
        b.set_posted(&ThreadKey::parse("k"), "999.1");
        assert!(matches!(
            b.settle(&ThreadKey::parse("k"), "reply"),
            StickyAction::Keep
        ));
        b.on_turn_start(&ThreadKey::parse("k"));
        b.tool("t2", "Read", "/x", ToolStatus::Done);
        b.set_posted(&ThreadKey::parse("k"), "999.2");
        assert!(
            matches!(b.settle(&ThreadKey::parse("k"), "no_reply"), StickyAction::Delete(ts) if ts == "999.2")
        );
    }


    /// The finished rows ride in one card, and its title says what went wrong without opening it.
    #[test]
    fn finished_rows_fold_into_one_card_whose_title_counts_the_trouble() {
        let mut b = StickyBoard::default();
        b.tool("t1", "Bash", "cargo test", ToolStatus::Done);
        b.tool("t2", "Bash", "cargo build", ToolStatus::Error);
        b.tool("t3", "Bash", "rm -rf /tmp/x", ToolStatus::Deny);
        let blocks = b.take_dirty(10_000).pop().unwrap().2;
        let cards: Vec<&serde_json::Value> = blocks
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["type"] == "task_card")
            .collect();
        assert_eq!(cards.len(), 1, "{blocks}");
        assert_eq!(cards[0]["status"], "complete");
        let title = cards[0]["title"].as_str().unwrap();
        assert!(title.contains("1 failed") && title.contains("1 denied"), "{title}");
        let rows = text_of(&blocks);
        assert!(rows.contains("•  cargo test"), "{rows}");
        assert!(rows.contains("×  cargo build"), "{rows}");
        assert!(rows.contains("🚫  rm -rf /tmp/x"), "{rows}");
    }

    /// While anything is still running the card spins, so the mark the eye lands on is Slack's
    /// own and not a glyph of ours on a row that already finished.
    #[test]
    fn the_card_spins_while_the_turn_is_still_running() {
        let mut b = StickyBoard::default();
        b.tool("t1", "Read", "/a.rs", ToolStatus::Done);
        b.tool("t2", "Bash", "cargo test", ToolStatus::Pending);
        let blocks = b.take_dirty(10_000).pop().unwrap().2;
        let card = blocks
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["type"] == "task_card")
            .unwrap();
        assert_eq!(card["status"], "in_progress", "{blocks}");

        // and settles to complete once the last row is done (the first post's ts is back by then)
        b.set_posted(&ThreadKey::parse("k"), "999.0");
        b.tool("t2", "Bash", "cargo test", ToolStatus::Done);
        let blocks = b.take_dirty(20_000).pop().unwrap().2;
        let card = blocks
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["type"] == "task_card")
            .unwrap();
        assert_eq!(card["status"], "complete", "{blocks}");
    }

    /// A duplicate `task_id` makes Slack refuse the whole update, and the progress message then
    /// freezes with nothing in the log to say why.
    #[test]
    fn every_task_id_in_one_message_is_unique() {
        let mut b = StickyBoard::default();
        let k = ThreadKey::parse("k");
        b.tool("t1", "Read", "/a.rs", ToolStatus::Done);
        b.push_narration(&k, "調べます");
        b.tool("t2", "Read", "/b.rs", ToolStatus::Done);
        b.push_narration(&k, "もう一度");
        b.tool("t3", "Read", "/c.rs", ToolStatus::Done);
        let blocks = b.take_dirty(10_000).pop().unwrap().2;
        let mut ids: Vec<&str> = blocks
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["task_id"].as_str())
            .collect();
        assert_eq!(ids.len(), 3, "{blocks}");
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 3, "task_id が重複している: {blocks}");
    }

    /// The running row must not be a card: a card folds shut, and what the agent is doing right
    /// now has to stay readable.
    #[test]
    fn the_running_row_is_a_section_not_a_card() {
        let mut b = StickyBoard::default();
        b.tool("t1", "Bash", "cargo test", ToolStatus::Pending);
        let blocks = b.take_dirty(10_000).pop().unwrap().2;
        let last = blocks.as_array().unwrap().last().unwrap();
        assert_eq!(last["type"], "section", "{blocks}");
        let text = last["text"]["text"].as_str().unwrap();
        assert!(text.starts_with("*◌ Bash*"), "{text}");
        assert!(text.contains("```\ncargo test\n```"), "{text}");
    }

    /// Work continuing after the answer goes to **a new progress message** (one under the answer).
    /// Rounds that chose silence (no_reply / react) stay silent after settling.
    #[test]
    fn work_after_a_reply_splits_into_a_new_sticky_but_silence_stays_silent() {
        let k = ThreadKey::parse("k");
        let mut b = StickyBoard::default();
        b.on_turn_start(&k);
        b.tool_at(&k, "t1", "Bash", "cargo test", ToolStatus::Done);
        b.set_posted(&k, "999.1");
        assert!(matches!(b.settle(&k, "reply"), StickyAction::Keep));

        // The narration right after the answer is the agent summing up its reply: never drawn,
        // or the reply's words appear a second time under the reply
        b.push_narration(&k, "Slack に返信しました。要点は…");
        b.tool_at(&k, "t2", "Read", "/x", ToolStatus::Done);
        b.push_narration(&k, "ついでに調べます");
        b.tool_at(&k, "t3", "Grep", "foo", ToolStatus::Done);
        b.push_narration(&k, "まとめると以上です");
        let dirty = b.take_dirty(99_000);
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].1, None, "返事の下に**新しく**出す(編集ではない)");
        assert!(
            !text_of(&dirty[0].2).contains("要点"),
            "返事のまとめを付箋に載せない: {}",
            text_of(&dirty[0].2)
        );
        assert!(
            text_of(&dirty[0].2).contains("● ついでに調べます"),
            "次のツールを前置きする地の文は出す: {}",
            text_of(&dirty[0].2)
        );
        assert!(
            !text_of(&dirty[0].2).contains("まとめると"),
            "後にツールが続かない地の文(まとめ)は出さない: {}",
            text_of(&dirty[0].2)
        );
        assert!(text_of(&dirty[0].2).contains("Read"), "{}", text_of(&dirty[0].2));
        assert!(
            !text_of(&dirty[0].2).contains("cargo test"),
            "前の付箋の行を持ち越さない: {}",
            text_of(&dirty[0].2)
        );

        // The next turn starts from a new progress message again
        b.on_turn_start(&k);
        b.push_narration(&k, "次のターン");
        let dirty = b.take_dirty(100_000);
        assert_eq!(dirty.len(), 1);
        assert!(text_of(&dirty[0].2).contains("● 次のターン"), "{}", text_of(&dirty[0].2));
        assert!(
            !text_of(&dirty[0].2).contains("ついでに"),
            "前ターンの遅刻分が混ざった"
        );

        // If there is only a closing remark (**no tool runs** after it), no progress message appears.
        // (No progress message holding only "● Replied in Slack." is left under the answer)
        let mut r = StickyBoard::default();
        r.on_turn_start(&k);
        r.tool_at(&k, "t1", "Bash", "ls", ToolStatus::Done);
        r.set_posted(&k, "999.3");
        assert!(matches!(r.settle(&k, "reply"), StickyAction::Keep));
        r.push_narration(&k, "Slack に返信しました。");
        assert!(
            r.take_dirty(99_000).is_empty(),
            "締めのナレーションだけでは新しい付箋を起こさない"
        );
        assert!(r.take_final(&k).is_none());
        // Dropping happens **at turn end**. Do not leave it behind in threads where no message comes next
        // (waiting for `on_turn_start` leaves behind entries for threads that never speak again).
        // Past that point the round is closed -- see `nothing_after_the_turn_ended_reaches_the_thread`
        r.on_turn_end(&k);
        r.tool_at(&k, "t2", "Read", "/x", ToolStatus::Done);
        assert!(
            r.take_dirty(100_000).is_empty(),
            "ターンが終わった後は何も起こさない"
        );

        // A round that chose silence — rows after settling do not create a progress message (prevents silence looking like a message)
        let mut q = StickyBoard::default();
        q.on_turn_start(&k);
        q.tool_at(&k, "t1", "Bash", "ls", ToolStatus::Done);
        q.set_posted(&k, "999.2");
        assert!(matches!(
            q.settle(&k, "no_reply"),
            StickyAction::Delete(ts) if ts == "999.2"
        ));
        q.push_narration(&k, "黙りました");
        assert!(
            q.take_dirty(99_000).is_empty(),
            "沈黙のあとのナレーションだけでは何も出さない"
        );
        // But **when real work runs**, the record is shown (the work is kept even after going silent)
        q.tool_at(&k, "t2", "Edit", "/x.rs", ToolStatus::Done);
        let after = q.take_dirty(99_000);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].1, None, "消した付箋を編集せず、新しく出す");
        assert!(text_of(&after[0].2).contains("Edit"), "{}", text_of(&after[0].2));
        assert!(q.take_final(&k).is_none());
    }

    /// The bug this guards, read off four live cases: the round replied, the turn ended, and then
    /// the harness asked the agent to keep talking ("no visible output"). What it wrote next was a
    /// summary for its terminal, and a tool it ran afterwards opened a progress message that
    /// replayed the summary -- clipped -- under the answer, reading as a broken duplicate reply.
    ///
    /// **Nothing that arrives after the turn ended reaches the thread**, text or tool.
    /// Continued work *within* the turn is untouched (the test above covers it).
    /// An agent that checks back every minute books its next look right after each reply. That
    /// booking opened a progress message under every answer, carrying the agent's summary of the
    /// reply -- the same words twice in a row.
    #[test]
    fn booking_the_next_look_after_a_reply_opens_nothing() {
        let k = ThreadKey::parse("k");
        let mut b = StickyBoard::default();
        b.on_turn_start(&k);
        b.tool_at(&k, "t1", "Bash", "ls", ToolStatus::Done);
        b.set_posted(&k, "999.1");
        let _ = b.take_dirty(10_000);
        assert!(matches!(b.settle(&k, "reply"), StickyAction::Keep));
        b.push_narration(&k, "返事を出しました。次の確認は1分後です。");
        for name in ["ScheduleWakeup", "CronCreate", "CronDelete", "CronList"] {
            b.tool_at(&k, name, name, "", ToolStatus::Pending);
            b.tool_at(&k, name, name, "", ToolStatus::Done);
        }
        assert!(b.take_dirty(99_000).is_empty(), "予約だけでは付箋を開かない");
        assert!(b.take_final(&k).is_none());

        // In a turn of its own (woken by the booking), the booking is not a row either
        b.on_turn_start(&k);
        b.tool_at(&k, "w1", "ScheduleWakeup", "", ToolStatus::Done);
        assert!(b.take_dirty(100_000).is_empty(), "予約の行は出さない");
    }

    /// The live case behind the second report: reply → booking → **one real tool** (adding a
    /// link to the issue) → the agent sums up its reply for its terminal → the turn ends. The tool
    /// rightly opened a progress message under the answer, and the summary that followed it was
    /// drawn there -- the reply's words a second time, right under the reply.
    ///
    /// Under an answer, narration is **held until a tool follows it** (then it introduces that
    /// work and is drawn above it). What is still held when the round ends is the summing up, and
    /// it is dropped.
    #[test]
    fn the_summing_up_after_work_that_followed_a_reply_is_not_drawn() {
        let k = ThreadKey::parse("k");
        let mut b = StickyBoard::default();
        b.on_turn_start(&k);
        b.tool_at(&k, "t1", "Bash", "ls", ToolStatus::Done);
        b.set_posted(&k, "999.1");
        let _ = b.take_dirty(10_000);
        assert!(matches!(b.settle(&k, "reply"), StickyAction::Keep));
        b.tool_at(&k, "w", "ScheduleWakeup", "", ToolStatus::Done);
        b.tool_at(&k, "t2", "mcp__claude_ai_Linear__save_issue", "HOME-19", ToolStatus::Pending);
        b.tool_at(&k, "t2", "mcp__claude_ai_Linear__save_issue", "HOME-19", ToolStatus::Done);
        b.push_narration(&k, "依頼を出しました。要点は…");
        let dirty = b.take_dirty(99_000);
        assert_eq!(dirty.len(), 1, "本物のツールは返事の下に付箋を開く");
        assert!(
            !text_of(&dirty[0].2).contains("要点"),
            "ツールのあとの返事のまとめを付箋に載せない: {}",
            text_of(&dirty[0].2)
        );
        assert!(!text_of(&dirty[0].2).contains("ScheduleWakeup"), "{}", text_of(&dirty[0].2));
        b.on_turn_end(&k);
        if let Some((_, last)) = b.take_final(&k) {
            assert!(!text_of(&last).contains("要点"), "{}", text_of(&last));
        }

        // Narration that a tool follows introduces that work: drawn, above it
        let mut c = StickyBoard::default();
        c.on_turn_start(&k);
        c.set_posted(&k, "999.2");
        assert!(matches!(c.settle(&k, "reply"), StickyAction::Keep));
        c.tool_at(&k, "t1", "Read", "/a", ToolStatus::Done);
        c.push_narration(&k, "もう一つ調べます");
        c.tool_at(&k, "t2", "Read", "/b", ToolStatus::Done);
        let text = text_of(&c.take_dirty(99_000)[0].2);
        let (said, read_b) = (text.find("● もう一つ調べます"), text.rfind("/b"));
        assert!(said.is_some() && said < read_b, "{text}");
    }

    /// The live case: an agent woke itself with a booked look (no message opened the turn, so
    /// nothing is owed and nothing settles it), booked the next one and wrote "." for its terminal.
    /// That "." became a progress message reading "● ." and stayed in the thread for good.
    #[test]
    fn a_round_that_ends_holding_only_prose_is_taken_down() {
        let k = ThreadKey::parse("k");
        let mut b = StickyBoard::default();
        b.on_turn_start(&k);
        b.tool_at(&k, "w", "ScheduleWakeup", "", ToolStatus::Done);
        b.push_narration(&k, ".");
        assert_eq!(b.take_dirty(10_000).len(), 1);
        assert_eq!(b.set_posted(&k, "999.1"), StickyAction::Keep);
        assert_eq!(b.on_turn_end(&k), StickyAction::Delete("999.1".into()));
        assert!(b.sticky_ts(&k).is_none());

        // The turn ends while the first post is still out: it is taken down when it lands
        b.on_turn_start(&k);
        b.push_narration(&k, ".");
        assert_eq!(b.take_dirty(20_000).len(), 1);
        assert_eq!(b.on_turn_end(&k), StickyAction::Keep);
        assert_eq!(b.set_posted(&k, "999.2"), StickyAction::Delete("999.2".into()));
        assert!(b.take_final(&k).is_none() && b.take_dirty(30_000).is_empty());

        // Never posted (inside the 1-second throttle): nothing goes out afterwards either
        b.on_turn_start(&k);
        b.push_narration(&k, ".");
        assert_eq!(b.on_turn_end(&k), StickyAction::Keep);
        assert!(b.take_final(&k).is_none() && b.take_dirty(40_000).is_empty());

        // Real work is a record and stays, prose and all
        b.on_turn_start(&k);
        b.push_narration(&k, "Issue を更新します");
        b.tool_at(&k, "t1", "mcp__claude_ai_Linear__save_issue", "WORK-1", ToolStatus::Done);
        let _ = b.take_dirty(50_000);
        let _ = b.set_posted(&k, "999.3");
        assert_eq!(b.on_turn_end(&k), StickyAction::Keep);
        assert_eq!(b.sticky_ts(&k).as_deref(), Some("999.3"));
    }

    /// The second live case, "● (返信なし。)": the agent's prose and an answer in the same round.
    /// Whatever ends the round — reply or silence — a message holding only prose does not stay.
    #[test]
    fn an_answered_round_never_leaves_prose_alone_behind() {
        let k = ThreadKey::parse("k");
        for kind in ["reply", "edit", "ask", "no_reply", "react"] {
            let mut b = StickyBoard::default();
            b.on_turn_start(&k);
            b.push_narration(&k, "(返信なし。)");
            let _ = b.take_dirty(10_000);
            let _ = b.set_posted(&k, "999.1");
            assert_eq!(b.settle(&k, kind), StickyAction::Delete("999.1".into()), "{kind}");
            // Prose written after the answer opens nothing, and the turn end has nothing left
            b.push_narration(&k, "(返信なし。)");
            assert!(b.take_dirty(20_000).is_empty(), "{kind}");
            assert_eq!(b.on_turn_end(&k), StickyAction::Keep, "{kind}");
            assert!(b.take_final(&k).is_none(), "{kind}");

            // Settled while the first post is still out: deleted once it lands
            let mut c = StickyBoard::default();
            c.on_turn_start(&k);
            c.push_narration(&k, ".");
            let _ = c.take_dirty(10_000);
            assert_eq!(c.settle(&k, kind), StickyAction::Keep, "{kind}");
            assert_eq!(c.set_posted(&k, "999.2"), StickyAction::Delete("999.2".into()), "{kind}");
        }

        // Prose not yet out when the answer comes (inside the 1-second throttle): the final
        // render the bridge draws before settling must not post it, or it lands after the take-down
        let mut d = StickyBoard::default();
        d.on_turn_start(&k);
        d.push_narration(&k, "(返信します)");
        assert!(d.take_final(&k).is_none(), "prose alone is not a final picture");
        assert_eq!(d.settle(&k, "reply"), StickyAction::Keep);
        assert!(d.take_dirty(99_000).is_empty() && d.sticky_ts(&k).is_none());

        // A reply keeps the tool rows as a record — that is the A/B decision, not this fix
        let mut b = StickyBoard::default();
        b.on_turn_start(&k);
        b.tool_at(&k, "t1", "Bash", "ls", ToolStatus::Done);
        let _ = b.take_dirty(10_000);
        let _ = b.set_posted(&k, "999.3");
        assert_eq!(b.settle(&k, "reply"), StickyAction::Keep);
    }

    #[test]
    fn nothing_after_the_turn_ended_reaches_the_thread() {
        let k = ThreadKey::parse("k");
        let mut b = StickyBoard::default();
        b.on_turn_start(&k);
        b.tool_at(&k, "t1", "Bash", "cargo test", ToolStatus::Done);
        b.set_posted(&k, "999.1");
        assert!(matches!(b.settle(&k, "reply"), StickyAction::Keep));
        b.on_turn_end(&k); // the agent stopped -- the round is over

        // The harness nudges it; everything from here is aimed at the terminal
        b.push_narration(&k, "Slack に返信しました。要点は…");
        b.tool_at(&k, "t2", "Bash", "git status", ToolStatus::Done);
        b.push_narration(&k, "まとめると以上です");
        assert!(
            b.take_dirty(99_000).is_empty(),
            "ターンが終わった後の地の文もツールも出さない"
        );
        assert!(b.take_final(&k).is_none());

        // The next turn is business as usual again
        b.on_turn_start(&k);
        b.push_narration(&k, "次のターン");
        let dirty = b.take_dirty(100_000);
        assert_eq!(dirty.len(), 1);
        assert!(text_of(&dirty[0].2).contains("● 次のターン"), "{}", text_of(&dirty[0].2));
    }

    #[test]
    fn interrupted_appends_notice_and_settles() {
        let mut b = StickyBoard::default();
        b.on_turn_start(&ThreadKey::parse("k"));
        b.tool("t1", "Bash", "x", ToolStatus::Pending);
        b.on_interrupted(&ThreadKey::parse("k"));
        let dirty = b.take_dirty(10_000);
        assert_eq!(dirty.len(), 1);
        // Goes "under" the progress rows as its own paragraph after one blank line (not a replacement)
        // Its own block under the running row — the blocks are the paragraphs now
        assert_eq!(
            text_of(&dirty[0].2),
            format!("*◌ Bash*\n```\nx\n```\n{}", interrupted_notice())
        );
        // After settling, new rows stay silent (until the next on_turn_start)
        b.push_narration(&ThreadKey::parse("k"), "続き");
        assert!(b.take_dirty(20_000).is_empty());
    }

    #[test]
    fn interrupted_with_no_progress_stands_alone() {
        let mut b = StickyBoard::default();
        b.on_turn_start(&ThreadKey::parse("k"));
        b.on_interrupted(&ThreadKey::parse("k"));
        let dirty = b.take_dirty(10_000);
        assert_eq!(dirty.len(), 1);
        // No blank line without preceding lines (the progress message never starts with a blank line)
        assert_eq!(text_of(&dirty[0].2), "└ `Interrupted by user.`");
    }

    /// A first post is out and its ts has not come back. **Nothing else may post this thread** —
    /// the post happens off the loop, so a flush one second later would otherwise open a second
    /// progress message in the same thread. A post that fails re-arms the next flush.
    #[test]
    fn a_thread_waiting_for_its_first_post_is_never_posted_twice() {
        let k = ThreadKey::parse("k");
        let mut b = StickyBoard::default();
        b.on_turn_start(&k);
        b.tool("t1", "Bash", "cargo test", ToolStatus::Pending);
        assert_eq!(b.take_dirty(10_000).len(), 1, "the first post goes out");
        b.tool("t2", "Read", "/x", ToolStatus::Done);
        assert!(b.take_dirty(11_100).is_empty(), "held while the post is out");
        assert!(b.take_final(&k).is_none(), "the final render waits as well");
        b.set_posted(&k, "999.0");
        let (ts, _) = b.take_final(&k).expect("drawn once the ts is known");
        assert_eq!(ts.as_deref(), Some("999.0"), "and as an update, not a post");

        // A post that did not land leaves the thread ready to try again
        let mut b = StickyBoard::default();
        b.on_turn_start(&k);
        b.tool("t1", "Bash", "cargo test", ToolStatus::Pending);
        assert_eq!(b.take_dirty(10_000).len(), 1);
        b.post_failed(&k);
        assert_eq!(b.take_dirty(11_100).len(), 1, "the next flush posts again");
    }

    #[test]
    fn final_flush_ignores_the_throttle() {
        let mut b = StickyBoard::default();
        b.on_turn_start(&ThreadKey::parse("k"));
        b.tool("t1", "Bash", "cargo test", ToolStatus::Pending);
        assert_eq!(b.take_dirty(10_000).len(), 1);
        b.set_posted(&ThreadKey::parse("k"), "999.0");
        b.tool("t1", "Bash", "cargo test", ToolStatus::Done);
        // Even within the throttle, the final render right before settling goes out (it does not freeze at ◌)
        assert!(
            b.take_dirty(10_100).is_empty(),
            "通常 flush はスロットルで出ない"
        );
        let (ts, body) = b.take_final(&ThreadKey::parse("k")).expect("final draw");
        assert_eq!(ts.as_deref(), Some("999.0"));
        let body = text_of(&body);
        assert!(body.contains("Ran 1 command") && body.contains("cargo test"), "{body}");
        assert!(
            b.take_final(&ThreadKey::parse("k")).is_none(),
            "2回目は返さない"
        );
        assert!(matches!(
            b.settle(&ThreadKey::parse("k"), "reply"),
            StickyAction::Keep
        ));
        assert!(
            b.take_final(&ThreadKey::parse("k")).is_none(),
            "settle 後は entry ごと消えている"
        );
    }
}
