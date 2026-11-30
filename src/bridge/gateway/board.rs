//! The ask board: **one post in the thread that asked**, listing every thread working under its asks
//! (asks of asks included) and what each is doing now, rewritten in place as they change.
//!
//! A thread that asks gets a board once one of its asks is open. Every minute (and right after an
//! ask is made or ended) the gateway reads the threads below it, the same reads `thread_activity`
//! makes, and rewrites the post when what it shows changed. A thread stays on the board until the
//! board is done; once every ask below has ended, the board is written one last time (all ended)
//! and left alone. **The post is kept**: a later ask from the same thread rewrites that same post,
//! now listing only the asks under way, instead of adding another post to the thread.
//!
//! **Kept near the bottom.** A post rewritten in place sinks out of sight as the thread goes on. When
//! what the board says changes and posts came after it, it is posted again at the bottom and the old
//! post deleted, at most every five minutes (each move is a new reply people following the thread see).
//! Written in `AGENTGW_BOARD_LANG` (`ja` / `en`, English by default).
//!
//! What each thread shows, in words a person reads: working, waiting (on a person, on its own ask
//! below, or for the next instruction after answering), stopped (still for the stall time, its turn
//! failed, its agent gone), cannot be read (its machine offline), or finished.
//!
//! Switched by `AGENTGW_ASK_BOARD` in the gateway's `.env`: `off` (the default — no board),
//! `observe` (nothing is posted; each new board text goes to the log and `ask-board.jsonl`), `on`.
//! Read at each round, so changing it needs no restart. Where the posts are is kept in
//! `ask-boards.json`, so a restart rewrites the same post instead of starting another.
//!
//! **Only asks made after the board was switched on, and moving within the last two hours, count.**
//! Asks nobody closed with `end_ask` stay open in the records for weeks; counting them put a board in
//! every old thread that ever asked something the moment the setting went on. When the board was
//! switched on is kept in `ask-board-on` (removed when it goes off), so a restart does not move it.

use super::*;
use crate::bridge::gateway::perms::LeadMode as BoardMode;
use crate::bridge::state::{AskState, AskedFrom};
use crate::i18n::Lang;

const MODE_KEY: [&str; 1] = ["AGENTGW_ASK_BOARD"];
/// The language the board is written in (`ja` / `en`, default English). Everything else the gateway posts
/// is English; the board is read by the person who asked, at a glance, so it may be in their language.
const LANG_KEY: [&str; 1] = ["AGENTGW_BOARD_LANG"];
const LOG_FILE: &str = "ask-board.jsonl";
const FILE: &str = "ask-boards.json";
const ROUND: std::time::Duration = std::time::Duration::from_secs(60);
/// When the board was switched on (epoch ms): asks made before it are not counted.
const ON_FILE: &str = "ask-board-on";
/// An ask with no movement for this long is not counted.
const FRESH_MS: u64 = 2 * 60 * 60_000;
/// The most a board's body may hold, in characters. Slack refuses a `markdown` block over about 12,000
/// (`msg_too_long`); a board listing every ask of asks under a busy thread passed that and failed every
/// round. Kept well below, since the heading and Slack's own counting ride on top.
const BODY_BUDGET: usize = 8_000;
/// The smallest budget a refused board is cut down to.
const MIN_BUDGET: usize = 1_000;
/// A board is moved to the bottom of its thread at most this often (ms). Each move is a new reply in the
/// thread, which the people following it are told of; a change in between is written in place and moved
/// at the first round after this.
const MOVE_GAP_MS: u64 = 5 * 60_000;
/// After an ask is made or ended, wait this long before reading, so the asked thread has its agent.
const SETTLE: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(0)
} else {
    std::time::Duration::from_secs(3)
};

/// A board as kept on disk.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Board {
    /// The post, once made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<String>,
    /// The asked threads shown, (channel, thread): every one ever open below while this board lives.
    #[serde(default)]
    pub members: Vec<(String, String)>,
    /// What the post says now, without its heading (memory only: a restart rewrites once).
    #[serde(skip)]
    pub body: String,
    /// Everything below has finished: the post is left alone until the thread asks again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
    /// The body's budget once Slack refused it as too long (memory only; 0 = [`BODY_BUDGET`]). Halved at
    /// each refusal, so the same refusal is not repeated every round.
    #[serde(skip)]
    pub budget: usize,
    /// What the post said (its [`gist`]) when it was last put at the bottom of the thread. Kept on disk,
    /// so a restart (every deploy) does not move every board once more.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub placed: String,
    /// When it was last moved to the bottom (ms).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub placed_at: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Board {
    fn budget(&self) -> usize {
        if self.budget == 0 { BODY_BUDGET } else { self.budget }
    }
}

#[derive(Default)]
pub struct BoardBook {
    /// "channel:thread" of the asking thread → its board.
    boards: HashMap<String, Board>,
    /// Asked thread → its link (they do not change).
    links: HashMap<(String, String), String>,
    /// Wakes the round early (an ask was made or ended).
    poke: Arc<tokio::sync::Notify>,
}

impl BoardBook {
    pub fn is_empty(&self) -> bool {
        self.boards.is_empty()
    }

    /// What the board in `key` said when it was last put at the bottom, and when.
    pub fn placed_of(&self, key: &str) -> Option<(String, u64)> {
        self.boards.get(key).map(|b| (b.placed.clone(), b.placed_at))
    }

    /// The post of the board in the asking thread `key` ("channel:thread"), once made.
    pub fn ts_of(&self, key: &str) -> Option<String> {
        self.boards.get(key).and_then(|b| b.ts.clone())
    }
}

pub fn load(dir: &StateDir) -> BoardBook {
    let boards = std::fs::read_to_string(dir.path().join(FILE))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    BoardBook { boards, ..Default::default() }
}

/// One asked thread as the board shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub depth: usize,
    pub name: String,
    pub link: String,
    pub title: String,
    pub status: Status,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Thinking or running a command. Which command is not shown: a command line means nothing to the
    /// person reading the board, and it can carry paths and values that are not theirs to read.
    Working,
    WaitingPerson,
    WaitingBelow,
    /// Answered and waiting for the next instruction (or for `end_ask`), what kind of answer not known.
    Answered,
    /// Its last answer was the result: finished, left open until the thread that asked closes it.
    Done,
    /// Its last answer was a question to the thread that asked.
    Asking,
    /// Owing an answer, it ended its work without one; still since this time (ms).
    StoppedOwing(u64),
    /// Handed the request, not yet started on it.
    Received,
    /// Still since this time (ms).
    Stopped(u64),
    Failed,
    Gone,
    Unreadable,
    Finished,
}

/// A thread owing an answer whose turn ended this long ago (ms) has stopped without answering; before
/// that it is between two steps of its work.
pub const OWING_GRACE_MS: u64 = 2 * 60_000;

/// What `snap` (an asked thread's activity, `None` = it could not be read) says, for an exchange
/// that is `open` (not ended), still owing an answer (`outstanding`), with asks of its own open below
/// that are still moving (`below`), whose last answer said it was `last_kind`, read at `now`, a thread
/// still for `limit_ms` mid-turn or owing being stopped.
pub fn status(
    snap: Option<&serde_json::Value>,
    open: bool,
    outstanding: bool,
    below: bool,
    last_kind: Option<&str>,
    now: u64,
    limit_ms: u64,
) -> Status {
    if !open {
        return Status::Finished;
    }
    let Some(snap) = snap.filter(|s| s.get("state").is_some()) else {
        return Status::Unreadable;
    };
    if let Some(still) = crate::bridge::gateway::stalls::judge(snap, outstanding && !below, limit_ms) {
        return Status::Stopped(now.saturating_sub(still.quiet_ms));
    }
    let quiet_ms = snap["last_activity_seconds_ago"].as_u64().unwrap_or(0) * 1000;
    match snap["state"].as_str().unwrap_or_default() {
        "running_tool" | "thinking" => Status::Working,
        "waiting_for_permission" | "waiting_for_person" => Status::WaitingPerson,
        "turn_failed" => Status::Failed,
        "agent_gone" => Status::Gone,
        "machine_offline" | "no_answer" => Status::Unreadable,
        _ if below => Status::WaitingBelow,
        // Owing an answer, nothing running and nothing moving below: it ended its work without answering
        "turn_ended" | "idle" if outstanding && quiet_ms >= OWING_GRACE_MS => Status::StoppedOwing(now.saturating_sub(quiet_ms)),
        "turn_ended" if outstanding => Status::Working,
        _ if outstanding => Status::Received,
        _ => match last_kind {
            Some("done") => Status::Done,
            Some("question") => Status::Asking,
            _ => Status::Answered,
        },
    }
}

/// Whether a thread in this state is still moving (so the thread that asked it is rightly waiting).
pub fn is_live(s: &Status) -> bool {
    matches!(s, Status::Working | Status::WaitingPerson | Status::WaitingBelow | Status::Received)
}

fn hhmm(ms: u64) -> String {
    crate::clock::iso8601_shown(ms).get(11..16).unwrap_or_default().to_string()
}

/// Words in the board's language.
fn say(lang: Lang, en: &str, ja: &str) -> String {
    match lang {
        Lang::En => en.to_string(),
        Lang::Ja => ja.to_string(),
    }
}

impl Status {
    fn shown(&self, lang: Lang) -> String {
        match self {
            Status::Working => say(lang, ":large_green_circle: working on it", ":large_green_circle: 作業中"),
            Status::WaitingPerson => say(lang, ":raising_hand: waiting for a person to decide", ":raising_hand: 人の判断を待っている"),
            Status::WaitingBelow => {
                say(lang, ":hourglass_flowing_sand: waiting for the asks it made, which are moving", ":hourglass_flowing_sand: 自分が出した依頼の返事を待っている(依頼先は動いている)")
            }
            Status::Answered => say(
                lang,
                ":speech_balloon: answered; not closed yet (waiting for the next instruction)",
                ":speech_balloon: 返事済み・まだ閉じていない(次の指示待ち)",
            ),
            Status::Received => say(lang, ":inbox_tray: just received the request", ":inbox_tray: 依頼を受け取ったところ"),
            Status::Done => say(lang, ":white_check_mark: finished; waiting to be closed", ":white_check_mark: 終わった・閉じるのを待っている"),
            Status::Asking => say(lang, ":question: asked a question; waiting for the answer", ":question: 質問を返した・その答えを待っている"),
            Status::StoppedOwing(at) => {
                let t = hhmm(*at);
                say(
                    lang,
                    &format!(":red_circle: stopped: ended its work without answering (no movement since {t})"),
                    &format!(":red_circle: 止まっている: 返事をせずに作業を終えた({t} から動きなし)"),
                )
            }
            Status::Stopped(at) => {
                let t = hhmm(*at);
                say(lang, &format!(":red_circle: stopped (no movement since {t})"), &format!(":red_circle: 止まっている({t} から動きなし)"))
            }
            Status::Failed => say(lang, ":red_circle: stopped (its last turn failed)", ":red_circle: 止まっている(最後の作業が失敗)"),
            Status::Gone => say(lang, ":red_circle: stopped (its agent went away)", ":red_circle: 止まっている(エージェントが落ちた)"),
            Status::Unreadable => say(lang, ":white_circle: cannot be read (machine offline?)", ":white_circle: 様子が読めない(マシンがオフライン?)"),
            // Closed, however: whether its answer came first is not kept, so it is not called "finished"
            Status::Finished => say(lang, ":lock: closed", ":lock: 閉じた"),
        }
    }
}

/// The board's body: one line per asked thread, asks of asks indented under the thread that made them.
///
/// Kept within `budget` characters: finished threads with nothing open below them are only counted, and
/// when what is left is still too long, the lines that do not fit are counted at the end.
pub fn render(lines: &[Line], budget: usize, lang: Lang) -> String {
    // A finished line stays when something under it (deeper, before the next line at its depth) is open
    let keep: Vec<bool> = (0..lines.len())
        .map(|i| {
            lines[i].status != Status::Finished
                || lines[i + 1..]
                    .iter()
                    .take_while(|l| l.depth > lines[i].depth)
                    .any(|l| l.status != Status::Finished)
        })
        .collect();
    let finished = keep.iter().filter(|k| !**k).count();
    let shown: Vec<String> = lines.iter().zip(&keep).filter(|(_, k)| **k).map(|(l, _)| line(l, lang)).collect();
    let tail = |more: usize| {
        let mut parts = Vec::new();
        if more > 0 {
            parts.push(say(lang, &format!("…and {more} more"), &format!("…ほか {more} 件")));
        }
        if finished > 0 {
            parts.push(say(
                lang,
                &format!(":lock: asks from this thread that are closed: {finished}"),
                &format!(":lock: このスレッドから出して、もう閉じた依頼 {finished} 件"),
            ));
        }
        parts.join("\n")
    };
    let mut out: Vec<&str> = Vec::new();
    let mut used = 0;
    for (i, l) in shown.iter().enumerate() {
        let room = budget.saturating_sub(tail(shown.len() - i).chars().count() + 1);
        let n = l.chars().count() + 1;
        if used + n > room {
            break;
        }
        out.push(l);
        used += n;
    }
    let mut body = out.join("\n");
    let rest = tail(shown.len() - out.len());
    if !rest.is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&rest);
    }
    body
}

/// What a board says that is worth moving it to the bottom for: which threads it lists and the state of
/// each. Not its wording, so rewording the board does not move every board once more.
pub fn gist(lines: &[Line]) -> String {
    lines.iter().map(|l| format!("{} {} {} {:?}", l.depth, l.name, l.title, l.status)).collect::<Vec<_>>().join("\n")
}

fn line(l: &Line, lang: Lang) -> String {
    let indent = "    ".repeat(l.depth);
    let title = if l.title.is_empty() { String::new() } else { format!(" {}", l.title) };
    format!("{indent}• [{}]({}){title} — {}", l.name, l.link, l.status.shown(lang))
}

fn heading(now: u64, finished: bool, lang: Lang) -> String {
    let t = hhmm(now);
    if finished {
        say(
            lang,
            &format!(":clipboard: *Asks from this thread* — all closed ({t})"),
            &format!(":clipboard: *このスレッドから出した依頼* — すべて閉じました({t})"),
        )
    } else {
        say(
            lang,
            &format!(":clipboard: *Asks from this thread and how each is doing* (updated {t})"),
            &format!(":clipboard: *このスレッドから出した依頼と、いまの様子*({t} 更新)"),
        )
    }
}

/// The asked threads under `channel`/`thread`, every state, in tree order (a thread's asks right under
/// it, oldest first), with their depth (0 = asked by this thread). A broken record looping back is
/// listed once.
pub fn tree(rows: &HashMap<String, (String, AskedFrom)>, channel: &str, thread: &str) -> Vec<(usize, String, String)> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::from([(channel.to_string(), thread.to_string())]);
    walk(rows, channel, thread, 0, &mut seen, &mut out);
    out
}

fn walk(
    rows: &HashMap<String, (String, AskedFrom)>,
    channel: &str,
    thread: &str,
    depth: usize,
    seen: &mut std::collections::HashSet<(String, String)>,
    out: &mut Vec<(usize, String, String)>,
) {
    let mut below: Vec<(String, String)> = rows
        .iter()
        .filter(|(_, (_, r))| r.channel == channel && r.thread_ts == thread)
        .map(|(ts, (c, _))| (c.clone(), ts.clone()))
        .collect();
    below.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    for (c, ts) in below {
        if seen.insert((c.clone(), ts.clone())) {
            out.push((depth, c.clone(), ts.clone()));
            walk(rows, &c, &ts, depth + 1, seen, out);
        }
    }
}

fn is_open(r: &AskedFrom) -> bool {
    r.state == AskState::Approved && !r.origin_closed
}

/// A Slack ts (`"1794749149.290569"`) as epoch milliseconds (0 when it is not one).
pub(super) fn ts_ms(ts: &str) -> u64 {
    ts.parse::<f64>().ok().filter(|s| *s > 0.0).map(|s| (s * 1000.0) as u64).unwrap_or(0)
}

/// Does the ask in thread `ts` count for a board: made at or after `on_since`, and moved (made, or its
/// agent active per `snap`) within [`FRESH_MS`] of `now`.
pub fn counts(ts: &str, snap: Option<&serde_json::Value>, on_since: u64, now: u64) -> bool {
    let made = ts_ms(ts);
    if made < on_since {
        return false;
    }
    let active = snap
        .and_then(|s| s["last_activity_seconds_ago"].as_u64())
        .map(|s| now.saturating_sub(s * 1000))
        .unwrap_or(0);
    now.saturating_sub(made.max(active)) <= FRESH_MS
}

/// Slack refused the board as too long: halve its budget, so the next round writes a shorter one
/// instead of the same refusal every minute.
fn shrink_if_too_long(board: &mut Board, key: &str, err: &str) {
    if !err.contains("msg_too_long") {
        return;
    }
    let next = (board.budget() / 2).max(MIN_BUDGET);
    if next < board.budget() {
        rlog("info", &format!("board: {key} too long for Slack; cutting it to {next} characters"));
    }
    board.budget = next;
}

impl Fleet {
    fn board_mode(&self) -> BoardMode {
        BoardMode::of(self.setting(&MODE_KEY).as_deref())
    }

    fn board_book(&self) -> std::sync::MutexGuard<'_, BoardBook> {
        self.boards.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Read the boards again soon: an ask was made or ended.
    pub(crate) fn poke_boards(&self) {
        let poke = self.board_book().poke.clone();
        poke.notify_one();
    }

    /// When the board was switched on: the record, or (first round after it went on) about now, written
    /// down. Taken one round back, so an ask made just before the first round still counts.
    fn on_since(&self, now: u64) -> u64 {
        let path = self.dir.path().join(ON_FILE);
        if let Some(ms) = std::fs::read_to_string(&path).ok().and_then(|t| t.trim().parse().ok()) {
            return ms;
        }
        let ms = now.saturating_sub(ROUND.as_millis() as u64);
        if let Err(e) = self.dir.write_atomic(ON_FILE, &ms.to_string()) {
            rlog("error", &format!("board: could not save {ON_FILE}: {e}"));
        }
        rlog("info", &format!("board: switched on; counting asks made from {}", crate::clock::iso8601(ms)));
        ms
    }

    /// The thread `channel`/`thread` was ended (exit / done / end_session): its board is taken down.
    /// The post that ends the thread lists what closed with it. Rewritten once more, the board repeated
    /// that and called asks cut off before answering "finished"; left as it was, it still said
    /// "working" above the post that says they were closed. A later ask from the thread starts a new one.
    pub(crate) async fn take_board_down(&self, channel: &str, thread: &str) {
        let key = format!("{channel}:{thread}");
        let Some(board) = self.board_book().boards.remove(&key) else {
            return;
        };
        self.save_boards();
        rlog("info", &format!("board: {key} ended with its thread; taken down"));
        if let Some(ts) = board.ts
            && let Err(e) = self.api.delete_message(channel, &ts).await
        {
            rlog("error", &format!("board: could not take down {key} ({ts}): {e}"));
        }
    }

    fn save_boards(&self) {
        let text = serde_json::to_string_pretty(&self.board_book().boards).unwrap_or_default();
        if let Err(e) = self.dir.write_atomic(FILE, &text) {
            rlog("error", &format!("board: could not save {FILE}: {e}"));
        }
    }

    fn board_log(&self, thread: &str, text: &str) {
        let line = serde_json::json!({"at": crate::clock::iso8601(now_ms()), "thread": thread, "text": text});
        let path = self.dir.path().join(LOG_FILE);
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{line}\n").as_bytes()));
        if let Err(e) = written {
            rlog("error", &format!("board: could not write {LOG_FILE}: {e}"));
        }
    }

    pub(crate) async fn drive_boards(self: Arc<Self>) {
        let poke = self.board_book().poke.clone();
        let mut tick = tokio::time::interval(ROUND);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = poke.notified() => tokio::time::sleep(SETTLE).await,
            }
            self.board_round(now_ms()).await;
        }
    }

    async fn asked_link(&self, channel: &str, thread: &str) -> String {
        let key = (channel.to_string(), thread.to_string());
        if let Some(l) = self.board_book().links.get(&key) {
            return l.clone();
        }
        let link = self.api.get_permalink(channel, thread).await.unwrap_or_default();
        if !link.is_empty() {
            self.board_book().links.insert(key, link.clone());
        }
        link
    }

    /// Write the board at the bottom of its thread: when posts came after it, post it again below them and
    /// take the old post down (so there is still one); when none did, rewrite it where it is.
    #[allow(clippy::too_many_arguments)]
    async fn move_board(&self, board: &mut Board, key: &str, channel: &str, thread: &str, ts: &str, text: &str, gist: String, now: u64) {
        let after = self.api.newer_in_thread(channel, thread, ts, 5).await;
        if let Ok(n) = after
            && n > 0
        {
            match self.api.post_markdown(channel, text, Some(thread)).await {
                Ok(new_ts) => {
                    if let Err(e) = self.api.delete_message(channel, ts).await {
                        rlog("error", &format!("board: old post {ts} of {key} not deleted: {e}"));
                    }
                    rlog("info", &format!("board: {key} moved to the bottom: {ts} -> {new_ts} ({n}+ posts after it)"));
                    board.ts = Some(new_ts);
                    board.placed = gist;
                    board.placed_at = now;
                }
                Err(e) => {
                    rlog("error", &format!("board: could not post {key} again at the bottom: {e}"));
                    shrink_if_too_long(board, key, &e);
                }
            }
            return;
        }
        match after {
            // Nothing after it: it is at the bottom already
            Ok(_) => board.placed = gist,
            Err(e) => rlog("info", &format!("board: could not read what came after {key} ({ts}): {e}")),
        }
        if let Err(e) = self.api.update_markdown(channel, ts, text).await {
            rlog("error", &format!("board: could not update {key} ({ts}): {e}"));
            shrink_if_too_long(board, key, &e);
        }
    }

    /// One round: start boards for threads with asks open, read what is below each, and rewrite the
    /// posts whose text changed; a board with nothing open below is written once more and let go.
    pub(crate) async fn board_round(&self, now: u64) {
        let mode = self.board_mode();
        if mode == BoardMode::Off {
            let had = !self.board_book().boards.is_empty();
            if had {
                self.board_book().boards.clear();
                self.save_boards();
            }
            let _ = std::fs::remove_file(self.dir.path().join(ON_FILE));
            return;
        }
        let on_since = self.on_since(now);
        let lang = Lang::parse(self.setting(&LANG_KEY).as_deref());
        let limit = self.stall_limit_ms();
        let rows = self.asks.lock().await.clone();
        // The threads that asked something still open since the board went on may get a board; a
        // finished board is read again only when its thread has such an ask
        let mut keys: Vec<String> =
            self.board_book().boards.iter().filter(|(_, b)| !b.done).map(|(k, _)| k.clone()).collect();
        for (_, r) in rows.iter().filter(|(ts, (_, r))| is_open(r) && ts_ms(ts) >= on_since).map(|(_, v)| v) {
            let key = format!("{}:{}", r.channel, r.thread_ts);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys.sort();
        let mut reads: HashMap<(String, String), Option<serde_json::Value>> = HashMap::new();
        let mut changed = false;
        for key in keys {
            let Some((channel, thread)) = key.split_once(':').map(|(c, t)| (c.to_string(), t.to_string())) else {
                continue;
            };
            let mut board = self.board_book().boards.get(&key).cloned().unwrap_or_default();
            let all = tree(&rows, &channel, &thread);
            // Reads each open thread made since the board went on, once a round
            let mut snap_of = async |c: &String, t: &String| -> Option<serde_json::Value> {
                let pair = (c.clone(), t.clone());
                if !reads.contains_key(&pair) {
                    let got = self.read_thread(c, t).await;
                    reads.insert(pair.clone(), got);
                }
                Some(reads.get(&pair).cloned().flatten().unwrap_or(serde_json::Value::Null))
            };
            let mut live = Vec::new();
            for (_, c, t) in &all {
                let open = rows.get(t).is_some_and(|(rc, r)| rc == c && is_open(r));
                if !open || ts_ms(t) < on_since {
                    continue;
                }
                let snap = snap_of(c, t).await;
                if counts(t, snap.as_ref(), on_since, now) {
                    live.push((c.clone(), t.clone()));
                }
            }
            if board.done {
                if live.is_empty() {
                    continue;
                }
                // Asked again: the same post, now showing only what is under way
                rlog("info", &format!("board: {key} asked again; rewriting the same post"));
                board.done = false;
                board.members.clear();
                board.body.clear();
            }
            for pair in &live {
                if !board.members.contains(pair) {
                    board.members.push(pair.clone());
                }
            }
            let shown: Vec<&(usize, String, String)> =
                all.iter().filter(|(_, c, t)| board.members.contains(&(c.clone(), t.clone()))).collect();
            let mut any_open = false;
            // Read first, then judged from the bottom up: whether a thread is rightly waiting on its own
            // asks depends on whether those are moving
            let mut found = Vec::new();
            for (depth, c, t) in shown {
                let Some((_, r)) = rows.get(t).filter(|(rc, _)| rc == c) else { continue };
                let open = is_open(r);
                any_open |= open;
                let snap = if open { snap_of(c, t).await } else { None };
                let below = rows.values().any(|(_, b)| b.channel == *c && b.thread_ts == *t && is_open(b));
                found.push((*depth, c.clone(), t.clone(), r.clone(), open, snap, below));
            }
            let mut statuses = vec![Status::Finished; found.len()];
            for i in (0..found.len()).rev() {
                let (depth, _, _, r, open, snap, below) = &found[i];
                let under: Vec<&Status> = (i + 1..found.len())
                    .take_while(|k| found[*k].0 > *depth)
                    .filter(|k| found[*k].0 == depth + 1)
                    .map(|k| &statuses[k])
                    .collect();
                // Asks below that are not on the board cannot be judged: taken as moving
                let moving = *below && (under.is_empty() || under.iter().any(|s| is_live(s)));
                statuses[i] = status(snap.as_ref(), *open, r.outstanding, moving, r.last_kind.as_deref(), now, limit);
            }
            let mut lines = Vec::new();
            for ((depth, c, t, r, ..), st) in found.into_iter().zip(statuses) {
                lines.push(Line {
                    depth,
                    name: self.channel_label(&c).await,
                    link: self.asked_link(&c, &t).await,
                    title: r.title.clone().unwrap_or_default(),
                    status: st,
                });
            }
            let body = render(&lines, board.budget(), lang);
            let gist = gist(&lines);
            // What it says moved on since it was put at the bottom: move it there again, at most every
            // MOVE_GAP_MS (the last write, all closed, goes at once — nothing follows it)
            let to_move = board.ts.is_some()
                && gist != board.placed
                && (!any_open || now.saturating_sub(board.placed_at) >= MOVE_GAP_MS);
            if !lines.is_empty() && (body != board.body || (to_move && mode == BoardMode::On)) {
                // The time it is written, not when the round began (a round posting many boards is slow)
                let text = format!("{}\n{body}", heading(now_ms(), !any_open, lang));
                if mode == BoardMode::On {
                    match board.ts.clone() {
                        Some(ts) if to_move => self.move_board(&mut board, &key, &channel, &thread, &ts, &text, gist, now).await,
                        Some(ts) => {
                            if let Err(e) = self.api.update_markdown(&channel, &ts, &text).await {
                                rlog("error", &format!("board: could not update {key} ({ts}): {e}"));
                                shrink_if_too_long(&mut board, &key, &e);
                            }
                        }
                        None => match self.api.post_markdown(&channel, &text, Some(&thread)).await {
                            Ok(ts) => {
                                board.ts = Some(ts);
                                board.placed = gist;
                                board.placed_at = now;
                            }
                            Err(e) => {
                                rlog("error", &format!("board: could not post in {key}: {e}"));
                                shrink_if_too_long(&mut board, &key, &e);
                            }
                        },
                    }
                } else {
                    rlog("info", &format!("board: {key} would show {} threads; observing, not posted", lines.len()));
                    self.board_log(&key, &text);
                }
                board.body = body;
                changed = true;
            }
            // Read each round while something below still counts (open asks gone quiet for hours do not
            // hold it); then kept as done, so the next ask from this thread rewrites the same post
            if live.is_empty() {
                rlog("info", &format!("board: {key} all finished; kept for the next ask"));
                board.done = true;
                changed = true;
            }
            self.board_book().boards.insert(key, board);
        }
        if changed {
            self.save_boards();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(ch: &str, th: &str, state: AskState) -> AskedFrom {
        AskedFrom {
            channel: ch.into(),
            thread_ts: th.into(),
            state,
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
    fn the_tree_lists_asks_of_asks_under_the_thread_that_made_them() {
        let mut rows = HashMap::new();
        rows.insert("3.0".to_string(), ("CC".to_string(), row("CB", "2.0", AskState::Approved)));
        rows.insert("2.0".to_string(), ("CB".to_string(), row("CA", "1.0", AskState::Approved)));
        rows.insert("4.0".to_string(), ("CD".to_string(), row("CA", "1.0", AskState::Ended)));
        rows.insert("9.0".to_string(), ("CZ".to_string(), row("CX", "8.0", AskState::Approved)));
        let t = tree(&rows, "CA", "1.0");
        assert_eq!(
            t,
            vec![(0, "CB".into(), "2.0".into()), (1, "CC".into(), "3.0".into()), (0, "CD".into(), "4.0".into())]
        );
        assert_eq!(tree(&rows, "CB", "2.0"), vec![(0, "CC".into(), "3.0".into())]);
    }

    #[test]
    fn a_loop_in_the_records_is_listed_once() {
        let mut rows = HashMap::new();
        rows.insert("2.0".to_string(), ("CB".to_string(), row("CA", "1.0", AskState::Approved)));
        rows.insert("1.0".to_string(), ("CA".to_string(), row("CB", "2.0", AskState::Approved)));
        assert_eq!(tree(&rows, "CA", "1.0"), vec![(0, "CB".into(), "2.0".into())]);
    }

    const LIMIT: u64 = 15 * 60_000;

    fn snap(state: &str, quiet_s: u64) -> serde_json::Value {
        serde_json::json!({"state": state, "summary": "s", "last_activity_seconds_ago": quiet_s,
            "running": [{"tool": "Bash", "detail": "cargo test\nmore", "seconds": 3}]})
    }

    #[test]
    fn each_state_reads_as_a_person_would_say_it() {
        let now: u64 = 100 * 60_000 + 9999 * 1000;
        assert_eq!(status(Some(&snap("running_tool", 5)), true, true, false, None, now, LIMIT), Status::Working);
        assert_eq!(status(Some(&snap("thinking", 5)), true, true, false, None, now, LIMIT), Status::Working);
        assert_eq!(status(Some(&snap("thinking", 20 * 60)), true, false, false, None, now, LIMIT), Status::Stopped(now - 20 * 60_000));
        assert_eq!(status(Some(&snap("waiting_for_permission", 9999)), true, true, false, None, now, LIMIT), Status::WaitingPerson);
        assert_eq!(status(Some(&snap("turn_ended", 9999)), true, false, false, None, now, LIMIT), Status::Answered);
        // What its last answer said it was
        assert_eq!(status(Some(&snap("turn_ended", 9999)), true, false, false, Some("done"), now, LIMIT), Status::Done);
        assert_eq!(status(Some(&snap("turn_ended", 9999)), true, false, false, Some("question"), now, LIMIT), Status::Asking);
        // Owing an answer with its turn over: between steps at first, then stopped without answering
        assert_eq!(status(Some(&snap("turn_ended", 30)), true, true, false, None, now, LIMIT), Status::Working);
        assert_eq!(status(Some(&snap("turn_ended", 180)), true, true, false, None, now, LIMIT), Status::StoppedOwing(now - 180_000));
        assert!(!is_live(&Status::StoppedOwing(0)) && !is_live(&Status::Done) && is_live(&Status::Working));
        assert_eq!(status(Some(&snap("idle", 30)), true, true, false, None, now, LIMIT), Status::Received);
        assert_eq!(status(Some(&snap("idle", 9999)), true, true, false, None, now, LIMIT), Status::Stopped(now - 9999 * 1000));
        // Owing an answer while its own ask below is open is waiting, however long
        assert_eq!(status(Some(&snap("turn_ended", 9999)), true, true, true, None, now, LIMIT), Status::WaitingBelow);
        assert_eq!(status(Some(&snap("turn_failed", 1)), true, false, false, None, now, LIMIT), Status::Failed);
        assert_eq!(status(Some(&snap("agent_gone", 1)), true, false, false, None, now, LIMIT), Status::Gone);
        assert_eq!(status(None, true, false, false, None, now, LIMIT), Status::Unreadable);
        assert_eq!(status(Some(&serde_json::Value::Null), true, false, false, None, now, LIMIT), Status::Unreadable);
        assert_eq!(status(None, false, false, false, None, now, LIMIT), Status::Finished);
    }

    #[test]
    fn only_asks_made_since_on_and_moving_lately_count() {
        let on = 1_796_022_600_000;
        let now = on + 3 * 60 * 60_000;
        let made_after = "1796022700.000100"; // after on, but 3 hours ago minus a bit
        // Made before the board went on: never, however busy
        assert!(!counts("1794323583.536209", Some(&snap("thinking", 1)), on, now));
        // Made after, its agent active a minute ago
        assert!(counts(made_after, Some(&snap("thinking", 60)), on, now));
        // Made after, quiet for three hours
        assert!(!counts(made_after, Some(&snap("idle", 3 * 60 * 60)), on, now));
        // Made after, nothing read: its making is its last movement
        assert!(!counts(made_after, None, on, now));
        assert!(counts(made_after, None, on, on + 60 * 60_000));
    }

    #[test]
    fn the_board_indents_asks_of_asks() {
        let l = |depth, name: &str, status| Line { depth, name: name.into(), link: format!("https://x/{name}"), title: "do it".into(), status };
        let body = render(&[l(0, "#a", Status::WaitingBelow), l(1, "#b", Status::Received)], BODY_BUDGET, Lang::En);
        let mut lines = body.lines();
        assert!(lines.next().unwrap().starts_with("• [#a](https://x/#a) do it — "));
        assert!(lines.next().unwrap().starts_with("    • [#b](https://x/#b) do it — "));
    }

    fn many(n: usize, status: impl Fn(usize) -> Status) -> Vec<Line> {
        (0..n)
            .map(|i| Line {
                depth: i % 3,
                name: format!("#channel-{i}"),
                link: format!("https://example.slack.com/archives/C0CGJ8WKKLL/p17960258{i:08}"),
                title: "OPS-99 依頼の題名がそこそこ長い場合の行の長さを確かめるための文".into(),
                status: status(i),
            })
            .collect()
    }

    #[test]
    fn finished_threads_with_nothing_open_below_are_only_counted() {
        let l = |depth, name: &str, status| Line { depth, name: name.into(), link: "https://x".into(), title: String::new(), status };
        let body = render(
            &[
                l(0, "#a", Status::Finished),
                l(1, "#b", Status::Received), // keeps #a, the thread it hangs from
                l(0, "#c", Status::Finished),
                l(1, "#d", Status::Finished),
            ],
            BODY_BUDGET,
            Lang::En,
        );
        assert!(body.contains("[#a]") && body.contains("[#b]"), "{body}");
        assert!(!body.contains("[#c]") && !body.contains("[#d]"), "{body}");
        assert!(body.ends_with(":lock: asks from this thread that are closed: 2"), "{body}");
    }

    #[test]
    fn a_board_of_many_asks_stays_within_slacks_limit() {
        // 120 open asks of asks, about 170 characters each: 20,000 characters unfitted, past Slack's 12,000
        let lines = many(120, |_| Status::Working);
        assert!(lines.iter().map(|l| line(l, Lang::En).chars().count() + 1).sum::<usize>() > 12_000);
        let body = render(&lines, BODY_BUDGET, Lang::En);
        let text = format!("{}\n{body}", heading(0, false, Lang::En));
        assert!(text.chars().count() <= 12_000 - 1_000, "{}", text.chars().count());
        assert!(body.chars().count() <= BODY_BUDGET);
        let last = body.lines().last().unwrap();
        assert!(last.contains("more") || last.contains("ほか"), "{last}");
        // Every line shown is whole, and the count at the end makes up the rest
        let shown = body.lines().filter(|l| l.trim_start().starts_with('•')).count();
        let more: usize = last.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap();
        assert_eq!(shown + more, 120);
        // Mostly finished: the finished are a count, the open ones all shown
        let body = render(&many(120, |i| if i % 3 == 0 && i < 30 { Status::Received } else { Status::Finished }), BODY_BUDGET, Lang::En);
        assert!(body.chars().count() <= BODY_BUDGET);
        assert!(!body.contains("…ほか") && !body.contains("…and"), "{body}");
    }

    #[test]
    fn the_board_can_be_written_in_japanese() {
        let l = |depth, name: &str, status| Line { depth, name: name.into(), link: "https://x".into(), title: "OPS-1 題".into(), status };
        let lines = [l(0, "#a", Status::Working), l(0, "#b", Status::Answered), l(0, "#c", Status::Finished), l(0, "#d", Status::Finished)];
        let body = render(&lines, BODY_BUDGET, Lang::Ja);
        assert_eq!(
            body,
            "• [#a](https://x) OPS-1 題 — :large_green_circle: 作業中\n\
             • [#b](https://x) OPS-1 題 — :speech_balloon: 返事済み・まだ閉じていない(次の指示待ち)\n\
             :lock: このスレッドから出して、もう閉じた依頼 2 件"
        );
        assert!(heading(0, false, Lang::Ja).starts_with(":clipboard: *このスレッドから出した依頼と、いまの様子*("), "{}", heading(0, false, Lang::Ja));
        // The command a thread runs is not shown in either language
        assert!(!render(&lines, BODY_BUDGET, Lang::En).contains('`'));
    }

    #[test]
    fn a_refused_board_is_cut_shorter_instead_of_refused_every_round() {
        let mut b = Board::default();
        assert_eq!(b.budget(), BODY_BUDGET);
        shrink_if_too_long(&mut b, "C:1", "Slack API error: msg_too_long");
        assert_eq!(b.budget(), BODY_BUDGET / 2);
        let lines = many(120, |_| Status::Received);
        let (long, short) = (render(&lines, BODY_BUDGET, Lang::En), render(&lines, b.budget(), Lang::En));
        assert_ne!(long, short, "the next round writes a different, shorter body");
        assert!(short.chars().count() <= BODY_BUDGET / 2);
        // Other failures leave it alone; it never goes below the floor
        shrink_if_too_long(&mut b, "C:1", "ratelimited");
        assert_eq!(b.budget(), BODY_BUDGET / 2);
        for _ in 0..10 {
            shrink_if_too_long(&mut b, "C:1", "msg_too_long");
        }
        assert_eq!(b.budget(), MIN_BUDGET);
    }
}
