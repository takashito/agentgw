//! The bot's Home in Slack: every thread by what it waits for, and the finished ones by day.
//!
//! Slack gives an app one Home tab and no way to name more, so the screens are switched by the buttons on
//! top, in words; what acts on a screen is an icon. The first lists the threads in four groups — being
//! worked on, waiting for the Owner, to be checked by the Owner, finished — and the one written in last
//! first within each, or by channel ([`Shown::by_channel`]). Words typed over the list leave only the threads with
//! them in the name ([`Shown::find`]). The second lists what was finished in the week or month picked from its
//! menu. The sign beside the menu brings the month's calendar, a button for each day with the number finished
//! on it, and takes it away ([`Shown::days`]): a phone puts every button on a row of its own, so the calendar
//! is not there until it is asked for. A day pressed narrows the list under it. A thread another thread asked for is not listed:
//! the one that asked stands for it, and moves to the group its work puts it in.
//!
//! **A title links only to a message Slack still has** ([`Posts`]): the newest one on record may have been
//! deleted since, or be a notice that agentgw gave the agent and never posted. **A thread with no message
//! left is not listed or counted** ([`GONE`]), and only Slack saying so makes it one.
//!
//! **That Slack takes a page does not say how it looks**: it shows a check box's words without their link,
//! only five buttons of a block (the rest behind "+ 2 more"), and no button smaller than 80 by 36 pixels.
//!
//! **Read afresh each time it is opened**: every machine is asked how its threads stand
//! ([`link::LinkFrame::ReadThreads`]); one that is away is shown as it last answered, and said to be
//! ([`FILE`]). A press redraws from what was just read. What the screen is showing (which screen, page,
//! month, day or week) travels in the view's own `private_metadata`, so nothing is kept here for it.
//!
//! **Only the Owner sees it**: a Home is one person's, and anyone else in the workspace can open the
//! bot's. They get a line saying so, with no thread named.

use super::*;
use crate::bridge::state::{AskState, AskedFrom};
use crate::clock::WallClock;
use chrono::{Datelike, Days, Months, NaiveDate};
use serde_json::{Value, json};

mod files;
use files::Files;
pub use files::SETTING as FILES_SETTING;

/// What each machine last answered, for when it is away.
const FILE: &str = "home-threads.json";
/// The threads (channel, ts) that Slack said it has no message of. That is for good, so it is asked once.
const GONE: &str = "home-gone.json";
/// Every button and menu here has an `action_id` starting with this.
pub const ACTION: &str = "home:";
/// How long a press may be answered from the last reading.
const FRESH_MS: u64 = 60_000;
/// How long a machine is waited for before it is shown as it last answered.
const WAIT: std::time::Duration = if cfg!(test) { std::time::Duration::from_millis(200) } else { std::time::Duration::from_secs(4) };
const PAGE: &str = "home-page.json";
/// The least time between two drawings that nobody asked for. Slack takes over a hundred a minute.
const GAP: std::time::Duration = if cfg!(test) { std::time::Duration::from_millis(20) } else { std::time::Duration::from_secs(2) };
/// How long after Slack did not take a page it is sent again.
const AGAIN: std::time::Duration = std::time::Duration::from_secs(30);
/// How often the open page is looked at with nothing told: a thread that stopped without its answer, say,
/// is known by the time that passed alone.
const LOOK: std::time::Duration = std::time::Duration::from_secs(60);
/// How often the machines are read with nobody looking, so one that goes away is not shown as of days ago.
const ROUND: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// Slack's limit on a Home's blocks.
const MAX_BLOCKS: usize = 100;
/// The lists of one page, in bytes. Slack takes a view of 250 KB.
const BYTES_MAX: usize = 150_000;
/// Threads of each group on the first page of the list (more of those waiting for the Owner), and on a
/// page of its own.
const FEW: usize = 12;
const FEW_OWNER: usize = 40;
const MANY: usize = 50;
/// Links looked up in Slack at a time.
const ASKS: usize = 20;
/// The same ahead of a press, with nobody waiting.
const READY_ASKS: usize = 4;
/// How far back "finished" goes on the first screen (the second has them all).
const RECENT_DAYS: u64 = 7;

/// How a thread stands on the machine that runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Working,
    /// Stopped at a permission prompt.
    Permission,
    /// Stopped at a question or a dialog with buttons.
    Choice,
    /// Its last reply asks the person something in words.
    Question,
    /// Its last turn failed, or its agent went away in the middle of one.
    Failed,
    /// Ended with `exit`.
    Ended,
    /// Its work is over, and nobody marked it done.
    Idle,
    Done,
}

/// One thread, as its machine says.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Row {
    pub channel: String,
    pub ts: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ts: Option<String>,
    pub state: State,
    /// The thread that asked for it, as its machine remembers (the gateway's own record comes first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_by: Option<(String, String)>,
    /// Opened for a scheduled run, and no person has written in it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_run: bool,
    /// The question to the person that is still open, also while the thread is at work (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<u64>,
    /// At work by the record, with no sign of it for long.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub still: bool,
    /// Since when (ms); for a finished thread, when it was finished.
    pub since: u64,
    /// When it was last written in, by a person or its Claude (ms). A machine from before this was sent says nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub talked: Option<u64>,
}

impl Row {
    fn talked_at(&self) -> u64 {
        self.talked.unwrap_or_else(|| self.since.max(self.last_ts.as_deref().map_or(0, board::ts_ms)))
    }
}

/// A machine's last answer.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct Answer {
    at: u64,
    rows: Vec<Row>,
}

#[derive(Default)]
pub struct HomeBook {
    /// Machine → its last answer. `None` until the file is read.
    answers: Option<BTreeMap<String, Answer>>,
    /// The machines that did not answer the last reading.
    silent: Vec<String>,
    read_at: u64,
    /// The page last pressed on, and what that press left it showing.
    left: Option<(String, Shown)>,
    /// Person → how many times their page was to be drawn. Only the latest is.
    turns: HashMap<String, u64>,
    /// Pages go to Slack one at a time, so that an older one does not land on a newer.
    gate: Arc<tokio::sync::Mutex<()>>,
    /// `https://<workspace>.slack.com`, once a link told it.
    site: Option<String>,
    posts: Posts,
    /// [`GONE`], read with the answers.
    gone: Threads,
    /// The Owner's page as Slack has it.
    page: Option<Page>,
    /// Told when a machine's threads changed.
    moved: Arc<tokio::sync::Notify>,
    /// Counts what is typed in the page's field, so that what was to follow words typed before is let go.
    typed: u64,
    /// When the first change that the page does not show yet came (ms), and from which machine.
    since: Option<(u64, String)>,
    /// The files as last read. `None` until the file is.
    files: Option<Files>,
    /// When the program that lists them was last started (ms), and whether it still runs.
    files_tried: u64,
    files_busy: bool,
    /// When a button of the trial was last pressed (ms), which one, and how many were.
    trial: Option<(u64, String, usize)>,
}

/// While this file is there, the Home has four more buttons ([`Fleet::try_press`]). For finding out what
/// makes Slack on a phone say that a press failed.
const TRIAL: &str = "home-trial";
/// The page is not drawn by itself for this long after a press of the trial, so that only the press shows.
const TRIAL_QUIET_MS: u64 = 60_000;

/// A page Slack has, to be kept current while it is open. Slack does not say when it is closed.
/// In a file ([`PAGE`]), so that a page left open goes on after a restart.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct Page {
    user: String,
    shown: Shown,
    /// What its blocks are named after ([`name_blocks`]).
    name: String,
    /// What is on it, without the names. Empty = not known.
    #[serde(skip)]
    content: String,
    /// The person's turn it was drawn in ([`HomeBook::turns`]): a later one is about to be drawn.
    #[serde(skip)]
    turn: u64,
}

type Threads = std::collections::HashSet<(String, String)>;

/// (channel, ts) → whether Slack has a message there to link to. Asked of Slack when the page first
/// links to it, and again once a message there was deleted.
type Posts = HashMap<(String, String), bool>;

/// The message a thread's link opens: the newest that Slack has, `None` when it has none. The one to ask
/// Slack about when that is not known yet.
fn links_to(r: &Row, posts: &Posts) -> Result<Option<String>, (String, String)> {
    for at in r.last_ts.iter().chain([&r.ts]) {
        let post = (r.channel.clone(), at.clone());
        match posts.get(&post) {
            Some(true) => return Ok(Some(post.1)),
            Some(false) => {}
            None => return Err(post),
        }
    }
    Ok(None)
}

// ── the threads, by group and by who asked whom ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    Owner,
    Check,
    Working,
    Done,
}

impl Group {
    const ALL: [Group; 4] = [Group::Working, Group::Owner, Group::Check, Group::Done];

    fn dot(self) -> &'static str {
        match self {
            Group::Owner => "🔴",
            Group::Check => "🟡",
            Group::Working => "🔵",
            Group::Done => "✅",
        }
    }

    fn name(self) -> String {
        match self {
            Group::Owner => crate::t!("Waiting for you", "Owner の返事・許可待ち"),
            Group::Check => crate::t!("Ready for your check", "確認待ち"),
            Group::Working => crate::t!("Working", "作業中"),
            Group::Done => crate::t!("Done", "完了"),
        }
    }

    /// What the group's page is asked for with.
    fn code(self) -> &'static str {
        match self {
            Group::Owner => "o",
            Group::Check => "c",
            Group::Working => "w",
            Group::Done => "d",
        }
    }
}

/// Why a thread is in its group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    Permission,
    Choice,
    Question,
    Failed,
    Ended,
    Over,
    Working,
    /// Its own work is over; threads it asked are at work.
    Below,
    /// A thread it asked, or one below that, is stopped until a person answers.
    BelowAsks,
    Done,
    /// An asked thread that answered, not closed by the thread that asked yet.
    Answered,
    /// An asked thread that asked back.
    AskedBack,
}

impl Why {
    /// What the line says after the time. `None`: the heading over it says enough.
    fn text(self) -> Option<String> {
        Some(match self {
            Why::Permission => crate::t!("needs a permission", "許可待ち"),
            Why::Choice => crate::t!("needs a choice", "選択待ち"),
            Why::Failed => crate::t!("stopped by a failure", "失敗して停止"),
            Why::Ended => crate::t!("ended with exit", "途中で終了"),
            Why::BelowAsks => crate::t!("a thread it asked needs you", "依頼先が返事・許可待ち"),
            Why::Answered => crate::t!("answered", "返事済み"),
            Why::AskedBack => crate::t!("asked the thread above", "依頼元に質問中"),
            Why::Question | Why::Over | Why::Working | Why::Below | Why::Done => return None,
        })
    }
}

#[derive(Clone, Debug)]
struct Node {
    row: Row,
    group: Group,
    why: Why,
    /// [`Row::talked_at`], which the threads below do not change.
    talked: u64,
    /// Its machine did not answer: this is how it stood at this time.
    as_of: Option<u64>,
    kids: Vec<usize>,
}

#[derive(Debug, Default)]
struct Forest {
    nodes: Vec<Node>,
    /// The threads no other listed thread asked for, newest first.
    roots: Vec<usize>,
    /// Those of them that share their title, channel and day with another: only the time tells them apart.
    twins: std::collections::HashSet<usize>,
}

impl Forest {
    #[cfg(test)]
    fn of(rows: Vec<(Row, Option<u64>)>, asks: &HashMap<String, (String, AskedFrom)>, now: u64) -> Forest {
        Forest::without(&Threads::new(), rows, asks, now)
    }

    /// The threads but for those `gone` from Slack. What such a thread asked for stands under the thread
    /// above it. With none above, it is listed itself while it is not finished: it may be waiting for the
    /// Owner. Finished, it stays out, as it was.
    fn without(gone: &Threads, rows: Vec<(Row, Option<u64>)>, asks: &HashMap<String, (String, AskedFrom)>, now: u64) -> Forest {
        // A conversation that moved may still be on record where it was: the one that moved last is it
        let mut latest: BTreeMap<(String, String), (Row, Option<u64>)> = BTreeMap::new();
        for (row, as_of) in rows {
            let key = (row.channel.clone(), row.ts.clone());
            if latest.get(&key).is_none_or(|(r, _)| r.since < row.since) {
                latest.insert(key, (row, as_of));
            }
        }
        let index: HashMap<(String, String), usize> = latest.keys().cloned().enumerate().map(|(i, k)| (k, i)).collect();
        let ask_of = |row: &Row| asks.get(&row.ts).filter(|(ch, _)| *ch == row.channel).map(|(_, a)| a);
        let is_gone: Vec<bool> = latest.keys().map(|k| gone.contains(k)).collect();
        let mut parents: Vec<Option<usize>> = latest
            .values()
            .map(|(row, _)| {
                let by = ask_of(row).map(|a| (a.channel.clone(), a.thread_ts.clone())).or_else(|| row.asked_by.clone())?;
                index.get(&by).copied()
            })
            .collect();
        let mut f = Forest::default();
        for (mut row, as_of) in latest.into_values() {
            // Whether it is still at work cannot be known: the question is what is left
            if let (State::Working, Some(_), Some(asked)) = (row.state, as_of, row.asked) {
                (row.state, row.since) = (State::Question, asked);
            }
            let (group, why) = own_place(&row, ask_of(&row), now);
            f.nodes.push(Node { talked: row.talked_at(), row, group, why, as_of, kids: Vec::new() });
        }
        let recorded = parents.clone();
        for p in parents.iter_mut() {
            for _ in 0..recorded.len() {
                match *p {
                    Some(above) if is_gone[above] => *p = recorded[above],
                    _ => break,
                }
            }
        }
        for (i, parent) in parents.iter().enumerate() {
            let orphan = parent.is_none() && recorded[i].is_some();
            if is_gone[i] || (orphan && f.nodes[i].group == Group::Done) {
                continue;
            }
            // Records that loop back on themselves would hide every thread in the loop
            let mut up = *parent;
            let mut steps = 0;
            while let Some(p) = up.filter(|p| *p != i && steps <= parents.len()) {
                up = parents[p];
                steps += 1;
            }
            match parent {
                Some(p) if up.is_none() => f.nodes[*p].kids.push(i),
                _ => f.roots.push(i),
            }
        }
        // A thread that is not at work itself is still under way while one it asked is
        let own: Vec<(Group, Why, u64)> = f.nodes.iter().map(|n| (n.group, n.why, n.row.since)).collect();
        // Not by one that hangs, or whose machine is away: the thread on top would be under way for good
        let moving: Vec<bool> = f.nodes.iter().map(|n| n.group == Group::Working && n.as_of.is_none() && !n.row.still).collect();
        for i in 0..f.nodes.len() {
            let below = f.below(i);
            let works_below = matches!(own[i].1, Why::Over | Why::Question | Why::AskedBack) && below.iter().any(|k| moving[*k]);
            // A prompt further down has stopped the work there, and may not be missed because the thread on
            // top is busy or over. A question in words waits until the work is over, as one on top does. A
            // failure below is left to the thread that asked, which is told of it
            let waits = |w: Why| w != Why::Failed && !(w == Why::Question && (moving[i] || works_below));
            let asks = below.iter().map(|k| own[*k]).filter(|(g, w, _)| *g == Group::Owner && waits(*w)).map(|(_, _, t)| t).min();
            let n = &mut f.nodes[i];
            if let Some(t) = asks.filter(|_| matches!(n.group, Group::Check | Group::Working)) {
                (n.group, n.why, n.row.since) = (Group::Owner, Why::BelowAsks, t);
            } else if works_below && asks.is_none() {
                (n.group, n.why) = (Group::Working, Why::Below);
            } else if n.row.by_run && n.row.state == State::Idle && n.group == Group::Check {
                // Nobody is there to mark it done, and it asks the Owner for nothing
                (n.group, n.why) = (Group::Done, Why::Done);
            }
        }
        let since: Vec<u64> = f.nodes.iter().map(|n| n.row.since).collect();
        f.roots.sort_by_key(|i| std::cmp::Reverse(since[*i]));
        let mut alike: HashMap<_, Vec<usize>> = HashMap::new();
        for i in &f.roots {
            let n = &f.nodes[*i];
            alike.entry((n.group.code(), &n.row.channel, plain_title(&n.row.title), day_of(n.row.since))).or_default().push(*i);
        }
        f.twins = alike.into_values().filter(|v| v.len() > 1).flatten().collect();
        f
    }

    /// Every thread under `i`, at any depth.
    fn below(&self, i: usize) -> Vec<usize> {
        let mut out = self.nodes[i].kids.clone();
        let mut n = 0;
        while n < out.len() {
            out.extend_from_slice(&self.nodes[out[n]].kids);
            n += 1;
        }
        out
    }

    fn roots_in(&self, g: Group, now: u64) -> Vec<usize> {
        let recent = now.saturating_sub(RECENT_DAYS * 86_400_000);
        self.roots
            .iter()
            .copied()
            .filter(|i| self.nodes[*i].group == g && (g != Group::Done || self.nodes[*i].row.since >= recent))
            .collect()
    }

    /// The finished threads with the day (in the shown zone) each was finished, newest first.
    fn finished(&self) -> Vec<(NaiveDate, usize)> {
        self.roots
            .iter()
            .copied()
            .filter(|i| self.nodes[*i].group == Group::Done)
            .map(|i| (day_of(self.nodes[i].row.since), i))
            .collect()
    }
}

/// Where a thread goes by its own state, and by the request it was opened for.
fn own_place(row: &Row, ask: Option<&AskedFrom>, now: u64) -> (Group, Why) {
    let closed = ask.is_some_and(|a| a.state == AskState::Ended || a.origin_closed);
    // A scheduled run takes nothing to the Owner: what the thread asks, it asks the Owner itself
    let ask = ask.filter(|a| !crate::chat::is_quiet(&a.channel));
    match row.state {
        State::Done => (Group::Done, Why::Done),
        State::Working => (Group::Working, Why::Working),
        // The thread that asked closed it: whatever it was left at, nobody is waited for
        _ if closed => (Group::Done, Why::Done),
        State::Permission => (Group::Owner, Why::Permission),
        State::Choice => (Group::Owner, Why::Choice),
        // Asked of the thread on top, which takes it to the Owner if it must
        State::Question if ask.is_some() => (Group::Check, Why::AskedBack),
        State::Question => (Group::Owner, Why::Question),
        State::Failed => (Group::Owner, Why::Failed),
        State::Ended => (Group::Check, Why::Ended),
        State::Idle => match ask {
            None => (Group::Check, Why::Over),
            Some(a) if a.outstanding => {
                // Between two steps of its work, or stopped without the answer it owes
                let still = now.saturating_sub(row.since) >= board::OWING_GRACE_MS;
                if still { (Group::Check, Why::Over) } else { (Group::Working, Why::Working) }
            }
            Some(a) if a.last_kind.as_deref() == Some("question") => (Group::Check, Why::AskedBack),
            Some(_) => (Group::Check, Why::Answered),
        },
    }
}

fn day_of(ms: u64) -> NaiveDate {
    WallClock::here(ms).date()
}

// ── what the screen is showing ──────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Shown {
    /// The list is divided by channel. Otherwise the thread written in last comes first.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    by_channel: bool,
    /// Only the threads with this in their name are listed.
    #[serde(skip_serializing_if = "Option::is_none")]
    find: Option<String>,
    /// The field to type that in is on the page.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    asking: bool,
    /// The finished threads by day, not the threads by state.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    done: bool,
    /// The files kept elsewhere, not threads ([`files`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    files: bool,
    /// The calendar's days are on the page. Slack does not say whether it is a phone that shows it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    days: bool,
    /// One group's own page ([`Group::code`]), or one folder's, by its name.
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// The first thread shown, counted from 0.
    #[serde(skip_serializing_if = "is_first")]
    from: usize,
    /// The calendar's month, by its first day. `None` = this month.
    #[serde(skip_serializing_if = "Option::is_none")]
    month: Option<NaiveDate>,
    /// A Saturday stands for its weekend.
    #[serde(skip_serializing_if = "Option::is_none")]
    day: Option<NaiveDate>,
    /// By its Monday.
    #[serde(skip_serializing_if = "Option::is_none")]
    week: Option<NaiveDate>,
}

fn is_first(n: &usize) -> bool {
    *n == 0
}

fn first_of(d: NaiveDate) -> NaiveDate {
    d.with_day(1).unwrap_or(d)
}

fn monday_of(d: NaiveDate) -> NaiveDate {
    d - Days::new(u64::from(d.weekday().num_days_from_monday()))
}

/// The days one button of the calendar stands for, first and last: Saturday and Sunday share one.
fn days_of(d: NaiveDate) -> (NaiveDate, NaiveDate) {
    match d.weekday().num_days_from_monday() {
        5 => (d, d + Days::new(1)),
        6 => (d - Days::new(1), d),
        _ => (d, d),
    }
}

impl Shown {
    fn of(metadata: &str) -> Shown {
        serde_json::from_str(metadata).unwrap_or_default()
    }

    /// The calendar as it opens at `now`: this week's threads, without the days.
    fn calendar_at(now: u64) -> Shown {
        Shown { done: true, week: Some(monday_of(day_of(now))), ..Default::default() }
    }

    /// What it shows after a press of `action` (without [`ACTION`]) with `value`.
    fn press(self, action: &str, value: &str) -> Shown {
        let date = value.parse::<NaiveDate>().ok();
        self.let_go().pressed(action, value, date)
    }

    /// Without the field. Only Enter keeps what was typed in it: anything else lets go of it, and of what the
    /// threads were filtered by meanwhile.
    fn let_go(self) -> Shown {
        match self.asking {
            true => Shown { asking: false, find: None, from: 0, ..self },
            false => self,
        }
    }

    fn pressed(self, action: &str, value: &str, date: Option<NaiveDate>) -> Shown {
        match action {
            ASK => Shown { asking: true, ..self },
            "done" => Shown { by_channel: self.by_channel, find: self.find, ..Shown::calendar_at(now_ms()) },
            // `board` is on pages drawn before that screen was taken away
            "list" | "board" => Shown { by_channel: self.by_channel, find: self.find, ..Default::default() },
            "group" => Shown { by_channel: self.by_channel, find: self.find, group: Some(value.to_string()), ..Default::default() },
            "files" => Shown { by_channel: self.by_channel, find: self.find, files: true, ..Default::default() },
            "folder" => Shown { by_channel: self.by_channel, find: self.find, files: true, group: Some(value.to_string()), ..Default::default() },
            "order" => Shown { by_channel: value == BY_CHANNEL, from: 0, ..self },
            // From the field, or by the button that says what was found (it is off then)
            "find" => Shown { find: words_to_find(value), from: 0, ..self },
            "from" => Shown { from: value.parse().unwrap_or(0), ..self },
            DAYS => Shown { days: value == SHOW, ..self },
            // A button on pages drawn before the menu held the months
            "month" => Shown { month: date.map(first_of), day: None, week: None, from: 0, ..self },
            // `d2026-12-21`, the week `w2026-12-20`, another month `m2026-11-01`, or the whole month
            "pick" => {
                let date = |c: char| value.strip_prefix(c).and_then(|d| d.parse::<NaiveDate>().ok());
                if let Some(m) = date('m') {
                    return self.press("month", &m.to_string());
                }
                Shown { day: date('d').map(|d| days_of(d).0), week: date('w').map(monday_of), from: 0, ..self }
            }
            // What is gone from the page (the menu of threads below others, say) changes nothing
            _ => self,
        }
    }

    /// What a listed thread's line says.
    fn line(&self) -> Line {
        match self.done {
            false if !self.by_channel => Line::Talked,
            true if self.day.is_some_and(|d| days_of(d).0 == days_of(d).1) => Line::Clock,
            true if !self.by_channel => Line::Finished,
            _ => Line::Since,
        }
    }
}

/// What was typed over the list, as it is kept.
fn words_to_find(typed: &str) -> Option<String> {
    let words = typed.split_whitespace().collect::<Vec<_>>().join(" ");
    (!words.is_empty()).then(|| words.chars().take(FIND_MAX).collect())
}

/// The longest text to look for that is kept (Slack takes 3,000 characters of `private_metadata`).
const FIND_MAX: usize = 100;

/// `s` for comparing: small letters, and the wide forms a Japanese keyboard types as the plain ones.
fn folded(s: &str) -> String {
    let narrow = |c| match c {
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
        '\u{3000}' => ' ',
        _ => c,
    };
    s.chars().map(narrow).flat_map(char::to_lowercase).collect()
}

/// What stands after a thread's title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Line {
    /// Since when it stands as it does, in few letters. Its channel is in the heading.
    Since,
    /// The same by the time alone: every thread listed is of one day.
    Clock,
    /// Its channel, and when it was last written in.
    Talked,
    /// When it was finished, with the time of day.
    Finished,
}

/// The value of [`Shown::by_channel`] on the button that chooses it.
const BY_CHANNEL: &str = "channel";

/// The button that brings the calendar's days ([`Shown::days`]) and takes them away, and its value when it brings them.
const DAYS: &str = "days";
const SHOW: &str = "show";

// ── drawing ─────────────────────────────────────────────────────────────────

/// What drawing needs besides what is shown.
struct Scene<'a> {
    forest: &'a Forest,
    site: &'a str,
    now: u64,
    /// Machines that did not answer, and when they last did (0 = never).
    silent: &'a [(String, u64)],
    posts: &'a Posts,
    /// `None` = this gateway lists none.
    files: Option<&'a Files>,
    /// The messages this drawing linked to without knowing whether Slack has them.
    unsure: std::cell::RefCell<Threads>,
    /// The threads shown with nothing to link to.
    bare: std::cell::RefCell<Threads>,
}

fn button(text: String, action: &str, value: impl Into<String>, chosen: bool) -> Value {
    let mut b = json!({
        "type": "button",
        "text": {"type": "plain_text", "text": text, "emoji": true},
        "action_id": format!("{ACTION}{action}"),
    });
    // Slack refuses the whole page over an empty value
    let value = value.into();
    if !value.is_empty() {
        b["value"] = value.into();
    }
    if chosen {
        b["style"] = "primary".into();
    }
    b
}

/// A button that is only a sign, with what it does said to a screen reader.
fn icon(sign: &str, says: String, action: &str, value: String) -> Value {
    let mut b = button(sign.into(), action, value, false);
    b["accessibility_label"] = says.into();
    b
}

/// A menu that acts when a line of it is chosen. `lines` is its `options` or its `option_groups`.
fn menu(says: String, action: &str, lines: (&str, Vec<Value>)) -> Value {
    let mut m = json!({
        "type": "static_select",
        "action_id": format!("{ACTION}{action}"),
        "placeholder": {"type": "plain_text", "text": says},
        "show_search_input": true,
    });
    m[lines.0] = lines.1.into();
    m
}

/// How much of the filter its button says, in halves of a Japanese letter: so much that the row stays one
/// beside a thread, with a number of three digits after it.
const FILTER_WIDE: usize = 12;
/// The same with the button of the files in that row.
const FILTER_WIDE_BY_FILES: usize = 9;

fn cut_to(words: &str, wide: usize) -> String {
    let mut left = wide;
    let end = words.char_indices().find(|(_, c)| {
        let w = if c.is_ascii() { 1 } else { 2 };
        let over = w > left;
        left = left.saturating_sub(w);
        over
    });
    end.map_or_else(|| words.to_string(), |(i, _)| format!("{}…", &words[..i]))
}

/// The order the threads are in, on a button that changes it to the other one. A menu would be as wide as
/// Slack makes every menu, whatever its words.
fn order(s: &Shown) -> Value {
    // The calendar's days are those the threads were finished on, and so is the order under it
    let newest = if s.done { crate::t!("last finished first", "完了が新しい順") } else { crate::t!("latest message first", "最新のやり取り順") };
    let channels = crate::t!("by channel", "チャンネルごと");
    let (says, now, next, value) = match s.by_channel {
        true => (crate::t!("⇅ By channel", "⇅ チャンネルごと"), channels, newest, "newest"),
        false => (crate::t!("⇅ Newest", "⇅ 新しい順"), newest, channels, BY_CHANNEL),
    };
    let mut b = button(says, "order", value, false);
    b["accessibility_label"] = crate::t!("Order: {now}. Press for {next}", "並べ方: {now}。押すと{next}").into();
    b
}

/// The field a part of a name is typed in: a menu that asks for its lines ([`Fleet::suggest`]), because
/// that is the only thing to type in that Slack draws in a row of buttons, and Enter chooses its line.
fn find_field(s: &Shown) -> Value {
    let says = if s.files { crate::t!("Part of a name", "ファイル名の一部") } else { crate::t!("Part of a name", "スレッド名の一部") };
    json!({
        "type": "external_select",
        "action_id": format!("{ACTION}{FIND}"),
        "placeholder": {"type": "plain_text", "text": says},
        "min_query_length": 1,
        "focus_on_load": true,
    })
}

/// The button that puts [`find_field`] in its place.
const ASK: &str = "ask";

/// The action of [`find_field`], and of the button that turns the filter off.
const FIND: &str = "find";

/// How long the field stays after the last typing in it. Slack does not say when it is left (a press beside it,
/// Esc), nor when Enter was pressed before it showed a line to choose, so this is what ends a typing given up.
const QUIET: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 1_000 } else { 10_000 });

fn option(text: String, value: String) -> Value {
    json!({"text": {"type": "plain_text", "text": text, "emoji": true}, "value": value})
}

fn actions(elements: Vec<Value>) -> Value {
    json!({"type": "actions", "elements": elements})
}

/// The buttons to the other pages of `all` lines, under the `held` of them from `from` on.
fn rest(all: usize, from: usize, held: usize) -> Option<Value> {
    let next = from + held;
    let mut nav = Vec::new();
    if from > 0 {
        nav.push(icon("←", crate::t!("Previous", "前へ"), "from", from.saturating_sub(MANY).to_string()));
    }
    if next < all {
        let left = all - next;
        nav.push(button(crate::t!("{left} more →", "残り {left} 件 →"), "from", next.to_string(), false));
    }
    (!nav.is_empty()).then(|| actions(nav))
}

fn header(text: String) -> Value {
    json!({"type": "header", "text": {"type": "plain_text", "text": text, "emoji": true}})
}

fn section(text: String) -> Value {
    json!({"type": "section", "text": {"type": "mrkdwn", "text": text}})
}

fn words(text: String) -> Value {
    json!({"type": "text", "text": text})
}

fn context(text: String) -> Value {
    json!({"type": "context", "elements": [{"type": "mrkdwn", "text": text}]})
}

/// `title` as the words of a link, looking the same. Slack asks "Double-check this link" when a link's words
/// name a site other than the one it goes to (and takes `notes.md` for a site), or hold a character it knows
/// from forged addresses. A word joiner — which is not one of those, and shows as nothing — keeps the words
/// from being read as an address; the unseen ones Slack asks about are left out.
fn link_words(title: &str) -> String {
    let mut out = String::new();
    let mut chars = title
        .chars()
        .filter(|c| !matches!(c, '\u{ad}' | '\u{180e}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{feff}'))
        .map(|c| if matches!(c, '\u{2009}' | '\u{200a}' | '\u{202f}') { ' ' } else { c })
        .peekable();
    while let Some(c) = chars.next() {
        // A Japanese full stop ends a sentence, and the space after it is the font's to set: only inside a name
        let in_name = out.ends_with(|p: char| p.is_ascii_alphanumeric()) && chars.peek().is_some_and(char::is_ascii_alphanumeric);
        out.push(c);
        let parts = match c {
            '.' | ':' | '@' | '\u{ff0e}' => chars.peek().is_some_and(|n| !n.is_whitespace()),
            '\u{3002}' | '\u{ff61}' => in_name,
            _ => false,
        };
        if parts {
            out.push('\u{2060}');
        }
    }
    out
}

/// A thread's name as plain words: Slack's markup for people and links is not shown raw.
fn plain_title(raw: &str) -> String {
    let out = whole_title(raw);
    match out.is_empty() {
        true => crate::t!("(no title)", "(題名なし)"),
        false => crate::text::truncate_chars(&out, 60),
    }
}

/// The same uncut, empty when there is none.
fn whole_title(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        // Cut in the middle of a link: the rest is not words
        let Some(end) = after.find('>') else {
            rest = if after.starts_with(['@', '#', '!']) || after.starts_with("http") { "" } else { after };
            break;
        };
        match after[..end].split_once('|') {
            Some((_, label)) => out.push_str(label),
            None if after.starts_with(['@', '#', '!']) || after.starts_with("http") => {}
            None => out.push_str(&after[..end]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    let out = out.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
    // An address says nothing in a list, and may stand right after a word: `ABC-1(https://…)`
    let mut words = String::new();
    let mut rest = out.as_str();
    while let Some(i) = rest.find("http://").or_else(|| rest.find("https://")) {
        words.push_str(&rest[..i]);
        rest = &rest[i..];
        rest = &rest[rest.find(|c: char| c.is_whitespace() || ")）>、。」".contains(c)).unwrap_or(rest.len())..];
    }
    words.push_str(rest);
    let out = words.replace("()", "").replace("（）", "").split_whitespace().collect::<Vec<_>>().join(" ");
    out.trim_matches(['*', '_', '`', '#', ' ']).to_string()
}

/// Text going into mrkdwn as it is.
fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn group_title(g: Group, n: usize) -> String {
    match g {
        Group::Done => crate::t!("{} {} in the last {RECENT_DAYS} days: {n}", "{} {}(最近{RECENT_DAYS}日) {n}件", g.dot(), g.name()),
        _ => crate::t!("{} {}: {n}", "{} {} {n}件", g.dot(), g.name()),
    }
}

fn date_words(d: NaiveDate, with_weekday: bool) -> String {
    let w = d.weekday().num_days_from_sunday() as usize;
    let en = d.format("%b %-d").to_string();
    let ja = format!("{}月{}日", d.month(), d.day());
    if !with_weekday {
        return crate::t!("{en}", "{ja}");
    }
    let (we, wj) = (["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][w], ["日", "月", "火", "水", "木", "金", "土"][w]);
    crate::t!("{we}, {en}", "{ja}({wj})")
}

/// `09:20`, with the date when it is not today.
fn time_words(ms: u64, now: u64) -> String {
    let t = WallClock::here(ms).hhmm();
    let (day, today) = (day_of(ms), day_of(now));
    if day == today {
        return t;
    }
    // In one piece: a list's lines are short, and a date cut in two is hard to read
    let year = if day.year() == today.year() { String::new() } else { crate::t!(", {}", "{}/", day.year()) };
    let (en, m, d) = (day.format("%b %-d"), day.month(), day.day());
    crate::t!("{en}{year} {t}", "{year}{m}/{d} {t}").replace(' ', "\u{a0}")
}

/// The same as short as it goes: the time for today, the date for another day.
fn short_time(ms: u64, now: u64) -> String {
    let (day, today) = (day_of(ms), day_of(now));
    if day == today {
        return WallClock::here(ms).hhmm();
    }
    let year = if day.year() == today.year() { String::new() } else { crate::t!(", {}", "{}/", day.year()) };
    let (en, m, d) = (day.format("%b %-d"), day.month(), day.day());
    crate::t!("{en}{year}", "{year}{m}/{d}").replace(' ', "\u{a0}")
}

impl Scene<'_> {
    fn node(&self, i: usize) -> &Node {
        &self.forest.nodes[i]
    }

    /// The thread's link: its newest message from a person, so a long thread opens where the talk is, or
    /// its first one. `None` when Slack has neither.
    fn link(&self, r: &Row) -> Option<String> {
        let at = links_to(r, self.posts).unwrap_or_else(|post| {
            self.unsure.borrow_mut().insert(post.clone());
            Some(post.1)
        });
        let Some(at) = at else {
            self.bare.borrow_mut().insert((r.channel.clone(), r.ts.clone()));
            return None;
        };
        Some(format!("{}/archives/{}/p{}?thread_ts={}&cid={}", self.site, r.channel, at.replace('.', ""), r.ts, r.channel))
    }

    /// Those of `all` that are shown, channel by channel (the channel with the newest first), and what
    /// each channel's heading says: how many it has, and how many of them are here when not all are.
    fn by_channel(&self, shown: &[usize], all: &[usize]) -> Vec<(&str, String, Vec<usize>)> {
        let channel = |i: &usize| self.node(*i).row.channel.as_str();
        let mut out: Vec<(&str, String, Vec<usize>)> = Vec::new();
        for i in shown {
            match out.iter_mut().find(|(c, ..)| *c == channel(i)) {
                Some((.., v)) => v.push(*i),
                None => out.push((channel(i), String::new(), vec![*i])),
            }
        }
        for (c, says, here) in &mut out {
            let (n, all) = (here.len(), all.iter().filter(|i| channel(i) == *c).count());
            *says = if n == all { crate::t!("  {n}", "  {n}件") } else { crate::t!("  {n} of {all}", "  {all}件中{n}件") };
        }
        out
    }

    fn title_link(&self, n: &Node) -> Value {
        let title = plain_title(&n.row.title);
        match self.link(&n.row) {
            Some(url) => json!({"type": "link", "url": url, "text": link_words(&title)}),
            None => words(title),
        }
    }

    fn place(&self, r: &Row) -> String {
        if crate::chat::slack::SlackId::is_dm(&r.channel) { crate::t!("Direct message", "DM") } else { format!("<#{}>", r.channel) }
    }

    /// What a line ends with: when, and why when the heading does not say.
    fn tail(&self, i: usize, line: Line) -> String {
        let n = self.node(i);
        let time = match line {
            Line::Talked => time_words(n.talked, self.now),
            Line::Finished => time_words(n.row.since, self.now),
            Line::Clock => WallClock::here(n.row.since).hhmm(),
            Line::Since if self.forest.twins.contains(&i) => time_words(n.row.since, self.now),
            Line::Since => short_time(n.row.since, self.now),
        };
        let away = n.as_of.filter(|_| n.why != Why::Done).map(|at| {
            let at = time_words(at, self.now);
            crate::t!("machine offline (as of {at})", "マシンがオフライン({at} の記録)")
        });
        let more: String = [n.why.text(), away].into_iter().flatten().map(|m| crate::t!(" · {m}", "・{m}")).collect();
        format!("\u{2002}{time}{more}")
    }

    /// Threads as a list: the title, which opens the thread, its channel when no heading says it (not `by_channel`), and its [`Scene::tail`].
    fn bullets(&self, threads: &[usize], line: Line, by_channel: bool) -> Value {
        let one = |i: &usize| {
            let n = self.node(*i);
            let mut elements = vec![self.title_link(n)];
            if !by_channel {
                elements.push(words("\u{2002}".into()));
                elements.push(match crate::chat::slack::SlackId::is_dm(&n.row.channel) {
                    true => words(self.place(&n.row)),
                    false => json!({"type": "channel", "channel_id": n.row.channel}),
                });
            }
            elements.push(words(self.tail(*i, line)));
            json!({"type": "rich_text_section", "elements": elements})
        };
        json!({"type": "rich_text_list", "style": "bullet", "indent": 0, "elements": threads.iter().map(one).collect::<Vec<_>>()})
    }

    /// The threads from `from` on, in one list or channel by channel ([`Shown::by_channel`]): at most `limit` of them, and as many as fit in
    /// `room` blocks and `bytes` (always one). Also how many of them are in it.
    fn list(&self, threads: &[usize], from: usize, limit: usize, room: usize, bytes: &mut usize, s: &Shown) -> (Vec<Value>, usize) {
        let from_here = &threads[from.min(threads.len())..];
        let line = s.line();
        let mut channels: Vec<&str> = Vec::new();
        let mut held = 0;
        for i in from_here.iter().take(limit) {
            let channel = self.node(*i).row.channel.as_str();
            let size: usize = self.bullets(&[*i], line, s.by_channel).to_string().len();
            let new = s.by_channel && !channels.contains(&channel);
            // Two blocks for each channel: its heading and its threads
            if held > 0 && ((new && 2 * (channels.len() + 1) > room) || size > *bytes) {
                break;
            }
            if new {
                channels.push(channel);
            }
            *bytes = bytes.saturating_sub(size);
            held += 1;
        }
        let mut out = Vec::new();
        if !s.by_channel {
            out.push(json!({"type": "rich_text", "elements": [self.bullets(&from_here[..held], line, false)]}));
            return (out, held);
        }
        for (_, says, here) in self.by_channel(&from_here[..held], threads) {
            out.push(section(format!("*{}*{says}", self.place(&self.node(here[0]).row))));
            out.push(json!({"type": "rich_text", "elements": [self.bullets(&here, line, true)]}));
        }
        (out, held)
    }

    /// One page of a long list, with the buttons to the rest under it.
    fn page(&self, threads: &[usize], room: usize, s: &Shown) -> Vec<Value> {
        let from = if s.from < threads.len() { s.from } else { 0 };
        let (mut out, held) = self.list(threads, from, MANY, room - 1, &mut BYTES_MAX.clone(), s);
        out.extend(rest(threads.len(), from, held));
        out
    }

    fn draw(&self, s: &Shown) -> Vec<Value> {
        // The setting may be gone since the page was drawn
        let on_files = s.files && self.files.is_some();
        let list = !s.done && !on_files && s.group.is_none();
        // One row beside a thread opened wide too, so what the list is filtered by goes on the button
        let mut top = vec![button(crate::t!("List", "一覧"), "list", "", list), button(crate::t!("Calendar", "カレンダー"), "done", "", s.done)];
        if self.files.is_some() {
            top.push(button(crate::t!("Reports", "Reports"), "files", "", on_files));
        }
        // The files have one order. With their button in the row, there is no room for this one beside the field
        if !on_files && !(s.asking && self.files.is_some()) {
            let mut order = order(s);
            // Nor for its words beside the filter's
            if self.files.is_some() && s.find.is_some() {
                order["text"]["text"] = "⇅".into();
            }
            top.push(order);
        }
        top.push(if s.asking { find_field(s) } else { self.filter(s) });
        let mut out = vec![actions(top)];
        if on_files {
            self.draw_files(s, &mut out);
            return out;
        }
        match s.done {
            true => self.draw_done(s, &mut out),
            false => self.draw_state(s, &mut out),
        }
        if !self.silent.is_empty() {
            out.push(context(self.away().join("\n")));
        }
        out
    }

    /// The button that brings the filter's field, or, while there is a filter, the one that says it and ends it.
    fn filter(&self, s: &Shown) -> Value {
        let Some(find) = &s.find else { return button(crate::t!("Filter", "絞り込む"), ASK, "", false) };
        // The calendar has a number on every day and over its list, each of other days
        let n = if s.done {
            String::new()
        } else {
            let n = self.found(s);
            crate::t!(" {n}", "{n}件")
        };
        let short = cut_to(find, if self.files.is_some() { FILTER_WIDE_BY_FILES } else { FILTER_WIDE });
        let mut b = icon(
            &crate::t!("\u{201c}{short}\u{201d}{n} ✕", "「{short}」{n} ✕"),
            crate::t!("Clear the filter \u{201c}{find}\u{201d}", "「{find}」での絞り込みを解除"),
            FIND,
            String::new(),
        );
        b["style"] = "primary".into();
        b
    }

    /// The machines it could not be read from, a line for each.
    fn away(&self) -> Vec<String> {
        let line = |(m, at): &(String, u64)| {
            let (m, when) = (esc(m), time_words(*at, self.now));
            match at {
                0 => crate::t!("{m} did not answer, so its threads are not here", "{m} は応答が無く、そのスレッドは出ていません"),
                _ => crate::t!("{m} is offline (as of {when})", "{m} はオフライン({when} の記録)"),
            }
        };
        self.silent.iter().map(line).collect()
    }

    /// Whether the thread has in its name what the list is filtered by.
    fn named(&self, i: usize, s: &Shown) -> bool {
        s.find.as_ref().is_none_or(|f| folded(&whole_title(&self.node(i).row.title)).contains(&folded(f)))
    }

    /// How many threads the screen has with the filter's words in their names.
    fn found(&self, s: &Shown) -> usize {
        if s.files && self.files.is_some() {
            return self.files_found(s);
        }
        if s.done {
            return self.finished(s).len();
        }
        Group::ALL.iter().flat_map(|g| self.forest.roots_in(*g, self.now)).filter(|i| self.named(*i, s)).count()
    }

    /// The finished threads the calendar counts and lists, with the day each was finished, newest first.
    fn finished(&self, s: &Shown) -> Vec<(NaiveDate, usize)> {
        self.forest.finished().into_iter().filter(|(_, i)| self.named(*i, s)).collect()
    }

    fn draw_state(&self, s: &Shown, out: &mut Vec<Value>) {
        let mut groups: Vec<(Group, Vec<usize>)> = Group::ALL.iter().map(|g| (*g, self.forest.roots_in(*g, self.now))).collect();
        if s.find.is_some() {
            for (_, threads) in &mut groups {
                threads.retain(|i| self.named(*i, s));
            }
            if groups.iter().all(|(_, t)| t.is_empty()) {
                out.push(context(crate::t!(
                    "None in this list. Threads finished more than {RECENT_DAYS} days ago are in the calendar.",
                    "この一覧にはありません。{RECENT_DAYS}日より前に完了したスレッドは、カレンダーで見られます。"
                )));
                return;
            }
        }
        if !s.by_channel {
            for (_, threads) in &mut groups {
                threads.sort_by_key(|i| std::cmp::Reverse(self.node(*i).talked));
            }
        }
        // One group's own page
        if let Some((g, threads)) = s.group.as_deref().and_then(|c| groups.iter().find(|(g, _)| g.code() == c)) {
            out.push(actions(vec![button(crate::t!("← Back to the list", "← 一覧に戻る"), "list", "", false)]));
            out.push(header(group_title(*g, threads.len())));
            if *g == Group::Check {
                out.push(check_hint());
            }
            if threads.is_empty() {
                out.push(context(crate::t!("None", "ありません")));
                return;
            }
            // One is left for the machines that are away
            out.extend(self.page(threads, MAX_BLOCKS - out.len() - 1, s));
            return;
        }
        let mut bytes = BYTES_MAX;
        for (n, (g, threads)) in groups.iter().enumerate() {
            out.push(header(group_title(*g, threads.len())));
            if threads.is_empty() {
                out.push(context(crate::t!("None", "ありません")));
                continue;
            }
            if *g == Group::Check {
                out.push(check_hint());
            }
            // Some room is left for the groups after this one
            let later: usize = groups[n + 1..].iter().map(|(_, t)| 3 + 2 * self.by_channel(&t[..t.len().min(FEW)], t).len()).sum();
            let limit = if *g == Group::Owner { FEW_OWNER } else { FEW };
            let room = MAX_BLOCKS - out.len() - later - 2;
            let (list, held) = self.list(threads, 0, limit, room, &mut bytes, s);
            out.extend(list);
            if held < threads.len() {
                let left = threads.len() - held;
                out.push(actions(vec![button(crate::t!("{left} more →", "残り {left} 件 →"), "group", g.code(), false)]));
            }
        }
    }

    /// The menu over the calendar, which says the month shown (the heading of the list says the week): the months next to the one shown, the way back to this one, and its weeks.
    fn period(&self, s: &Shown) -> Value {
        let finished = self.finished(s);
        let (this, month, last) = self.month(s);
        let count = |a: NaiveDate, b: NaiveDate| finished.iter().filter(|(d, _)| (a..=b).contains(d)).count();
        let name = |m: NaiveDate| {
            let (en, mo) = (m.format("%B"), m.month());
            crate::t!("{en}", "{mo}月")
        };
        let to = |words: String, m: NaiveDate| option(words, format!("m{m}"));
        let (before, after) = (month - Months::new(1), month + Months::new(1));
        let mut months = vec![to(crate::t!("← Previous month ({})", "← 前の月({})", name(before)), before)];
        if after < this {
            months.push(to(crate::t!("→ Next month ({})", "→ 次の月({})", name(after)), after));
            months.push(to(crate::t!("Back to this month ({})", "今月に戻る({})", name(this)), this));
        } else if after == this {
            months.push(to(crate::t!("→ Next month (this month)", "→ 次の月(今月)"), after));
        }

        let line = |words: String, n: usize, value: String| option(crate::t!("{words}: {n}", "{words} {n}件"), value);
        let mut weeks = vec![line(crate::t!("Whole month", "月全体"), count(month, last), "all".into())];
        for w in monday_of(month).iter_weeks().take_while(|w| *w <= last) {
            let (n, here) = (count(w, w + Days::new(6)), s.week == Some(w));
            if n > 0 || here {
                weeks.push(line(week_in_menu(w), n, format!("w{w}")));
            }
        }
        let group = |label: String, options: Vec<Value>| json!({"label": {"type": "plain_text", "text": label}, "options": options});
        let groups = vec![group(crate::t!("Another month", "月を移る"), months), group(crate::t!("Weeks of {}", "{}の週", name(month)), weeks)];
        menu(month_name(month), "pick", ("option_groups", groups))
    }

    /// The sign beside the menu, green while the days are there as the chosen screen's button is.
    fn days(&self, s: &Shown) -> Value {
        let (says, value) = match s.days {
            false => (crate::t!("Show the days of the calendar", "カレンダーの日付を表示"), SHOW),
            true => (crate::t!("Hide the days of the calendar", "カレンダーの日付を隠す"), "hide"),
        };
        let mut b = icon("📅", says, DAYS, value.into());
        if s.days {
            b["style"] = "primary".into();
        }
        b
    }

    /// The first days of this month and of the one shown, and the last day of the one shown.
    fn month(&self, s: &Shown) -> (NaiveDate, NaiveDate, NaiveDate) {
        let this = first_of(day_of(self.now));
        let month = s.month.unwrap_or(this);
        (this, month, month + Months::new(1) - Days::new(1))
    }

    fn draw_done(&self, s: &Shown, out: &mut Vec<Value>) {
        let finished = self.finished(s);
        let (_, month, last) = self.month(s);
        let count = |a: NaiveDate, b: NaiveDate| finished.iter().filter(|(d, _)| (a..=b).contains(d)).count();
        let (what, from, to) = match (s.day, s.week) {
            (Some(d), _) => {
                let (a, b) = days_of(d);
                let (first, last) = (date_words(a, true), date_words(b, true));
                let what = if a == b { first } else { crate::t!("{first} and {last}", "{first}・{last}") };
                (crate::t!(" {what}", "{what} "), a, b)
            }
            (None, Some(w)) => (crate::t!(" {}", "{} ", week_words(w)), w, w + Days::new(6)),
            (None, None) => (crate::t!(" in {}", "{} ", month_name(month)), month, last),
        };
        out.push(actions(vec![self.period(s), self.days(s)]));
        if s.days {
            out.push(weekdays());
            out.extend(calendar(month, last, s, count));
        }
        let threads: Vec<usize> = finished.iter().filter(|(d, _)| (from..=to).contains(d)).map(|(_, i)| *i).collect();
        let n = threads.len();
        out.push(header(crate::t!("✅ Done{what}: {n}", "✅ {what}完了 {n}件")));
        if threads.is_empty() {
            let elsewhere = if s.find.is_some() { finished.len() - count(month, last) } else { 0 };
            out.push(context(match elsewhere {
                0 => crate::t!("None", "ありません"),
                n => crate::t!("None. Other months have {n}.", "ありません。ほかの月に{n}件あります。"),
            }));
            return;
        }
        // One is left for the machines that are away
        out.extend(self.page(&threads, MAX_BLOCKS - out.len() - 1, s));
    }
}

fn month_name(m: NaiveDate) -> String {
    let en = m.format("%B %Y").to_string();
    let (y, mo) = (m.year(), m.month());
    crate::t!("{en}", "{y}年{mo}月")
}

fn week_words(w: NaiveDate) -> String {
    let (a, b, en) = (date_words(w, false), date_words(w + Days::new(6), false), week_en(w));
    crate::t!("{en}", "{a}〜{b}")
}

/// `Dec 21–27`, with the second month only when it is another one.
fn week_en(w: NaiveDate) -> String {
    let b = w + Days::new(6);
    let to = if w.month() == b.month() { b.day().to_string() } else { b.format("%b %-d").to_string() };
    format!("{}–{to}", w.format("%b %-d"))
}

/// The same for the menu, which cuts what it shows as chosen at about 145 pixels, the number after it included.
fn week_in_menu(w: NaiveDate) -> String {
    let (a, b) = (w, w + Days::new(6));
    let en = week_en(w);
    let ja = format!("{}/{}〜{}/{}", a.month(), a.day(), b.month(), b.day());
    crate::t!("{en}", "{ja}")
}

/// A weekend's words with the same blank at both sides, as wide as the widest of its column: the words are in
/// the middle and the buttons under each other of one width. The days before it need none, for all of theirs
/// are narrower than the 80 pixels Slack gives every button.
///
/// The widths are those of Slack's bold letters, in hundredths of a pixel. The blanks are the two that Slack
/// keeps at the ends of a button's words, so a side can be off by less than a pixel.
fn in_the_middle(words: &str) -> String {
    const DIGIT: usize = 870;
    const SPACE: usize = 365;
    let wide = |s: &str| -> usize {
        let of = |c: char| match c {
            '0'..='9' | '–' => DIGIT,
            ' ' => SPACE,
            '(' | ')' | '[' | ']' => 412,
            'A'..='z' => 772,
            _ => 1500,
        };
        s.chars().map(of).sum()
    };
    let side = wide(&crate::t!("12–13 (16)", "12–13日 16")).saturating_sub(wide(words)) / 2;
    let pairs = (0..=side / DIGIT + 1).flat_map(|d| (0..5).map(move |s| (d, s)));
    let (digits, spaces) = pairs.min_by_key(|(d, s)| (d * DIGIT + s * SPACE).abs_diff(side)).unwrap_or_default();
    let blank = "\u{2007}".repeat(digits) + &"\u{a0}".repeat(spaces);
    format!("{blank}{words}{blank}")
}

/// The names over the calendar's columns: buttons that cannot be pressed, for only those are as wide as the
/// buttons under them on every screen. They have an action of their own, so that no press is taken for one.
fn weekdays() -> Value {
    let days = crate::t!("Mon Tue Wed Thu Fri", "月 火 水 木 金");
    let weekend = in_the_middle(&crate::t!("Sat–Sun", "土日"));
    let name = |n: &str| {
        let mut b = button(n.into(), "weekday", "", false);
        b["disabled"] = true.into();
        b
    };
    actions(days.split(' ').chain([weekend.as_str()]).map(name).collect())
}

/// A row of buttons for each week, with the date and the number finished on each. Saturday and Sunday are on
/// one: Slack hides all but five buttons of a row that has seven, and its table has no column narrower than
/// 120 pixels. A day with nothing finished says only its date. The chosen one pressed once more shows the
/// whole month.
///
/// The words are as short as they are for the row to fit beside a thread opened wide (559 pixels).
fn calendar(month: NaiveDate, last: NaiveDate, s: &Shown, count: impl Fn(NaiveDate, NaiveDate) -> usize) -> Vec<Value> {
    let day = |d: NaiveDate, w: NaiveDate| {
        let (a, b) = days_of(d);
        let (n, chosen) = (count(a, b), s.day.is_some_and(|d| days_of(d).0 == a));
        let dates = if a == b { a.day().to_string() } else { format!("{}–{}", a.day(), b.day()) };
        let words = match n {
            0 => crate::t!("{dates}", "{dates}日"),
            _ => crate::t!("{dates} ({n})", "{dates}日 {n}"),
        };
        // Slack has one color to give. While the threads are filtered it shows where the ones found are,
        // so the days whose threads are listed are told by brackets
        let picked = chosen || s.week == Some(w);
        let (words, colored) = match s.find {
            Some(_) if picked => (format!("[{words}]"), n > 0),
            Some(_) => (words, n > 0),
            None => (words, picked),
        };
        let words = if a == b { words } else { in_the_middle(&words) };
        let value = if chosen { "all".into() } else { format!("d{a}") };
        let mut button = button(words, "pick", value, colored);
        let name = if a == b { date_words(a, true) } else { crate::t!("{} and {}", "{}と{}", date_words(a, true), date_words(b, true)) };
        let said = crate::t!("{name}: {n} done", "{name} 完了 {n}件");
        button["accessibility_label"] = if picked { crate::t!("{said}, chosen", "{said}、選択中") } else { said }.into();
        button
    };
    let weeks = monday_of(month).iter_weeks().take_while(|w| *w <= last);
    weeks.map(|w| actions(w.iter_days().take(6).map(|d| day(d, w)).collect())).collect()
}

// ── opening and pressing ────────────────────────────────────────────────────

/// How a thread leaves "ready for your check".
fn check_hint() -> Value {
    context(crate::t!("Claude's work is over. Write `done` in a thread to mark it done.", "Claude の作業は終わっています。スレッドに `done` と書くと完了になります。"))
}

/// Slack refuses the whole page over two buttons of one block with the same `action_id`: a repeated one gets
/// a number, which a press leaves out again ([`pressed`]).
fn tell_apart(block: &mut Value) {
    let elements = block.get_mut("elements").and_then(|e| e.as_array_mut());
    let mut seen: HashMap<String, usize> = HashMap::new();
    for b in elements.into_iter().flatten() {
        let Some(id) = b["action_id"].as_str().map(String::from) else { continue };
        let n = seen.entry(id.clone()).or_default();
        *n += 1;
        if *n > 1 {
            b["action_id"] = format!("{id}:{n}").into();
        }
    }
}

/// Which of the Home's buttons was pressed. `None` = not one of them.
fn pressed(action_id: &str) -> Option<&str> {
    action_id.strip_prefix(ACTION)?.split(':').next()
}

/// Pages drawn since the start.
static NAMED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A name never used before for the blocks of a page: under an old one, Slack may keep showing what was
/// chosen there instead of what this page says.
fn new_name() -> String {
    format!("{}-{}", now_ms(), NAMED.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// The same page drawn again keeps its names, so that Slack changes what is on it in place.
fn name_blocks(view: &mut Value, page: &str) {
    for (i, b) in view["blocks"].as_array_mut().into_iter().flatten().enumerate() {
        b["block_id"] = format!("{page}-{i}").into();
    }
}

/// What a person sees of `view`, to tell whether another one differs.
fn content(view: &Value) -> String {
    view.to_string()
}

/// Which drawing of the page a press was on, by the name of its block.
fn page_of(action: &Value) -> Option<&str> {
    Some(action["block_id"].as_str()?.rsplit_once('-')?.0)
}

/// Which drawing a press was on, for the log: a press sent again after the page was drawn anew is on an
/// older one than the page that is open.
fn pressed_on(page: Option<&str>, open: Option<&str>) -> String {
    match (page, open) {
        (Some(p), Some(o)) if p == o => format!(", on the open page {p}"),
        (Some(p), o) => format!(", on page {p} while {} is open", o.unwrap_or("none")),
        (None, _) => String::new(),
    }
}

fn view(mut blocks: Vec<Value>, shown: &Shown) -> Value {
    blocks.iter_mut().for_each(tell_apart);
    json!({
        "type": "home",
        "private_metadata": serde_json::to_string(shown).unwrap_or_default(),
        "blocks": blocks,
    })
}

/// What a press chose: the button's value, or the option of a menu.
fn chosen(action: &Value) -> String {
    [&action["value"], &action["selected_option"]["value"]]
        .iter()
        .find_map(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

impl Fleet {
    /// Whether `action` was pressed on the Home. When it was, it is answered (off the event loop).
    pub(crate) fn take_home_press(self: &Arc<Self>, action: &Value, body: &Value) -> bool {
        let Some(name) = action["action_id"].as_str().and_then(pressed) else {
            if body["view"]["type"] == "home" {
                rlog("warn", &format!("home: a press on something that is not ours: {}", action["action_id"]));
            }
            return false;
        };
        let view = &body["view"];
        let user = body["user"]["id"].as_str().unwrap_or_default().to_string();
        let timing = action["action_ts"].as_str().and_then(|t| t.parse::<f64>().ok()).zip(body["came_ms"].as_u64()).map(|(at, came)| {
            let on_the_way = came as i64 - (at * 1000.0) as i64;
            let answered = body["answered_us"].as_u64().unwrap_or_default();
            format!("came {on_the_way} ms after its action_ts, answered {answered} us later, taken up {} ms later", now_ms().saturating_sub(came))
        });
        if name == "trial" {
            rlog("info", &format!("home: trial {}: {}", chosen(action), timing.as_deref().unwrap_or("no times on it")));
            let (fleet, which) = (self.clone(), chosen(action));
            tokio::spawn(async move { fleet.try_press(&user, which).await });
            return true;
        }
        let open = self.home.lock().unwrap_or_else(|e| e.into_inner()).page.as_ref().map(|p| p.name.clone());
        rlog("info", &format!("home: press {name}: {}{}", timing.as_deref().unwrap_or("no times on it"), pressed_on(page_of(action), open.as_deref())));
        let (shown, typed) = {
            let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            // Pressed again before the page was drawn anew: it goes on from the press before
            let page = page_of(action).map(|p| format!("{user} {p}"));
            let before = b.left.take().filter(|(p, _)| Some(p) == page.as_ref()).map(|(_, s)| s);
            let shown = before.unwrap_or_else(|| Shown::of(view["private_metadata"].as_str().unwrap_or_default()));
            let shown = shown.press(name, &chosen(action));
            b.left = page.map(|p| (p, shown.clone()));
            b.typed += 1;
            (shown, b.typed)
        };
        let (fleet, turn) = (self.clone(), self.next_turn(&user));
        tokio::spawn(async move {
            let (asking, on_files) = (shown.asking, shown.files);
            fleet.draw_home(&user, shown, false, turn).await;
            if on_files {
                fleet.look_at_files(&user).await;
            }
            if asking {
                fleet.leave_field(typed).await;
            }
        });
        true
    }

    /// A press of the trial, answered in one of four ways: 1 draws nothing, 2 draws the page under the names
    /// it has, 3 draws it under new names three seconds later, and 4 right away, as every other press does.
    async fn try_press(&self, user: &str, which: String) {
        if self.owner().as_deref() != Some(user) {
            return;
        }
        {
            let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            let n = b.trial.as_ref().map_or(0, |t| t.2) + 1;
            b.trial = Some((now_ms(), which.clone(), n));
        }
        match which.as_str() {
            "1" => return,
            "3" => tokio::time::sleep(std::time::Duration::from_secs(3)).await,
            _ => {}
        }
        let turn = self.next_turn(user);
        let gate = self.home.lock().unwrap_or_else(|e| e.into_inner()).gate.clone();
        let _one = gate.lock().await;
        let Some(page) = self.home.lock().unwrap_or_else(|e| e.into_inner()).page.clone() else { return };
        let view = self.home_view(&page.shown, crate::bridge::thread_lang::person(user)).await;
        let name = if which == "2" { page.name.clone() } else { new_name() };
        self.publish_page(user, view, &page.shown, name, turn, &format!("trial {which}, ")).await;
    }

    /// The four buttons of the trial, under the page's top row.
    fn add_trial(&self, view: &mut Value) {
        if !self.dir.join(TRIAL).exists() {
            return;
        }
        let last = self.home.lock().unwrap_or_else(|e| e.into_inner()).trial.clone();
        let said = last.map_or_else(|| crate::t!("Test", "試験"), |(_, which, n)| crate::t!("Test: {which} was drawn ({n})", "試験: {which} を描きました({n}回目)"));
        let one = |n: &str| {
            let mut b = button(crate::t!("Test {n}", "試験 {n}"), "trial", n, false);
            b["action_id"] = format!("{ACTION}trial:{n}").into();
            b
        };
        if let Some(blocks) = view["blocks"].as_array_mut() {
            let at = blocks.len().min(1);
            blocks.insert(at, section(said));
            blocks.insert(at + 1, actions(["1", "2", "3", "4"].map(one).to_vec()));
        }
    }

    /// The lines for the page's field while somebody types in it: one that filters by the words typed, or
    /// none when no thread has them, which Slack says itself (and Enter then waits for the words that come
    /// after, such as those a Japanese reading is about to be turned into). Each is its text and its value.
    ///
    /// The threads on the page are filtered by them right away, for as long as the field is there.
    pub(crate) async fn suggest(self: &Arc<Self>, body: &Value) -> Vec<(String, String)> {
        let start = std::time::Instant::now();
        let user = body["user"]["id"].as_str().unwrap_or_default();
        if body["action_id"].as_str().and_then(pressed) != Some(FIND) || self.owner().as_deref() != Some(user) {
            return Vec::new();
        }
        let shown = Shown::of(body["view"]["private_metadata"].as_str().unwrap_or_default());
        let Some(words) = words_to_find(body["value"].as_str().unwrap_or_default()) else { return Vec::new() };
        let (rows, silent) = self.threads();
        let (posts, gone) = {
            let b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            (b.posts.clone(), b.gone.clone())
        };
        let asks = self.asks.lock().await.clone();
        let now = now_ms();
        let files = self.files();
        let forest = Forest::without(&gone, rows, &asks, now);
        let scene = Scene { forest: &forest, site: "", now, silent: &silent, posts: &posts, files: files.as_ref(), unsure: Default::default(), bare: Default::default() };
        let shown = Shown { find: Some(words.clone()), asking: true, from: 0, ..shown };
        let n = scene.found(&shown);
        // What this screen does not have may be on the other one, and the page says so
        let any = n > 0 || !shown.files && scene.found(&Shown { done: !shown.done, ..shown.clone() }) > 0;
        let typed = {
            let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            b.typed += 1;
            b.typed
        };
        rlog("info", &format!("home: asked for lines while typing: {n} found, answered in {} ms", start.elapsed().as_millis()));
        let (fleet, found) = (self.clone(), any.then(|| shown.clone()));
        tokio::spawn(async move {
            if let Some(shown) = found {
                fleet.filter_under_field(&shown, typed).await;
            }
            fleet.leave_field(typed).await;
        });
        if !any {
            return Vec::new();
        }
        let short = crate::text::truncate_chars(&words, 40);
        let says = crate::i18n::with(crate::bridge::thread_lang::person(user), || crate::t!("Filter by \u{201c}{short}\u{201d}: {n}", "「{short}」で絞り込む {n}件"));
        vec![(says, words)]
    }

    /// Draw the open page with its threads filtered as in `shown`. Its blocks keep their names, so the
    /// field keeps what is typed in it.
    async fn filter_under_field(&self, shown: &Shown, typed: u64) {
        let gate = self.home.lock().unwrap_or_else(|e| e.into_inner()).gate.clone();
        let _one = gate.lock().await;
        let Some(page) = self.page_with_field(typed) else { return };
        if page.shown == *shown {
            return;
        }
        let view = self.home_view(shown, crate::bridge::thread_lang::person(&page.user)).await;
        // Enter, or more words, may have come meanwhile
        if self.page_with_field(typed).is_some() {
            self.publish_page(&page.user, view, shown, page.name, page.turn, "filtered while typing, ").await;
        }
    }

    /// The open page, when its field is still there and nothing was typed or pressed since `typed`.
    fn page_with_field(&self, typed: u64) -> Option<Page> {
        let b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        let page = b.page.clone().filter(|p| p.shown.asking && b.typed == typed)?;
        (b.turns.get(&page.user).copied().unwrap_or_default() == page.turn).then_some(page)
    }

    /// Take the field away after [`QUIET`], unless something was typed or pressed by then.
    async fn leave_field(&self, typed: u64) {
        tokio::time::sleep(QUIET).await;
        let Some(page) = self.page_with_field(typed) else { return };
        let turn = self.next_turn(&page.user);
        self.draw_home(&page.user, page.shown.let_go(), false, turn).await;
    }

    /// The bot's page was opened. Only its Home tab is ours to draw (the event comes for the others too).
    pub(crate) fn on_home_opened(self: &Arc<Self>, event: &Value) {
        if event["tab"].as_str() != Some("home") {
            return;
        }
        let shown = Shown { from: 0, group: None, ..Shown::of(event["view"]["private_metadata"].as_str().unwrap_or_default()).let_go() };
        let user = event["user"].as_str().unwrap_or_default().to_string();
        let (fleet, turn) = (self.clone(), self.next_turn(&user));
        tokio::spawn(async move {
            let on_files = shown.files;
            fleet.draw_home(&user, shown, true, turn).await;
            if on_files {
                fleet.look_at_files(&user).await;
            }
        });
    }

    fn next_turn(&self, user: &str) -> u64 {
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        let turn = b.turns.entry(user.to_string()).or_default();
        *turn += 1;
        *turn
    }

    async fn draw_home(&self, user: &str, shown: Shown, afresh: bool, turn: u64) {
        if user.is_empty() {
            return;
        }
        let latest = || self.home.lock().unwrap_or_else(|e| e.into_inner()).turns.get(user) == Some(&turn);
        let gate = self.home.lock().unwrap_or_else(|e| e.into_inner()).gate.clone();
        let one = gate.lock().await;
        if !latest() {
            return;
        }
        let lang = crate::bridge::thread_lang::person(user);
        if self.owner().as_deref() != Some(user) {
            let said = crate::i18n::with(lang, || crate::t!("Only the Owner of this agentgw can see its threads here.", "ここにスレッドが出るのは、この agentgw の Owner だけです。"));
            self.publish(user, view(vec![section(said)], &Shown::default()), "").await;
            return;
        }
        let start = std::time::Instant::now();
        // A press is answered with what is known. When that is old, the machines are asked after it
        let read_at = self.home.lock().unwrap_or_else(|e| e.into_inner()).read_at;
        let old = !afresh && read_at != 0 && now_ms().saturating_sub(read_at) >= FRESH_MS;
        if !old {
            self.read_threads(afresh).await;
        }
        let read = start.elapsed().as_millis();
        let page = self.home_view(&shown, lang).await;
        let took = format!("read {read} ms, made {} ms, ", start.elapsed().as_millis() - read);
        self.publish_page(user, page, &shown, new_name(), turn, &took).await;
        drop(one);
        if !old {
            return;
        }
        self.read_threads(true).await;
        self.draw_changes().await;
    }

    /// Send the Owner's page, and remember it as the one to keep current. Whether Slack took it.
    async fn publish_page(&self, user: &str, mut view: Value, shown: &Shown, name: String, turn: u64, took: &str) -> bool {
        let content = content(&view);
        name_blocks(&mut view, &name);
        let sent = self.publish(user, view, took).await;
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        if !sent {
            // The page before stays, and what it was to show is tried again
            let left = b.page.get_or_insert_with(|| Page { user: user.into(), name: name.clone(), ..Default::default() });
            (left.shown, left.name, left.content, left.turn) = (shown.clone(), name, String::new(), turn);
            return false;
        }
        b.since = None;
        let saved = b.page.as_ref().is_some_and(|p| p.name == name && p.user == user);
        let page = Page { user: user.into(), shown: shown.clone(), name, content, turn };
        if !saved
            && let Ok(text) = serde_json::to_string(&page)
            && let Err(e) = crate::state_dir::write_atomic_mode(&self.dir.join(PAGE), &text, Some(0o600))
        {
            rlog("error", &format!("home: {PAGE} save failed: {e}"));
        }
        b.page = Some(page);
        true
    }

    /// A thread is being ended: the page says so before the threads below it are closed.
    pub(crate) fn thread_ended(&self, channel: &str, thread: &str, done: bool) {
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms();
        let row = b.answers.iter_mut().flatten().flat_map(|(m, a)| a.rows.iter_mut().map(move |r| (m, r))).find(|(_, r)| r.channel == channel && r.ts == thread);
        let Some((machine, row)) = row else { return };
        (row.state, row.since) = (if done { State::Done } else { State::Ended }, now);
        row.talked = Some(now);
        let machine = machine.clone();
        b.since.get_or_insert((now, machine));
        b.moved.notify_one();
    }

    /// Something the page is drawn from may have changed.
    pub(crate) fn home_moved(&self) {
        self.home.lock().unwrap_or_else(|e| e.into_inner()).moved.notify_one();
    }

    /// A machine said by itself how its threads stand now.
    pub(crate) fn threads_changed(&self, machine: &str, threads: &Value) {
        let Ok(rows) = serde_json::from_value::<Vec<Row>>(threads["rows"].clone()) else { return };
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        // Nothing was read yet: the first reading takes this in too
        let Some(answers) = b.answers.as_mut() else { return };
        let answer = answers.entry(machine.to_string()).or_default();
        let same = answer.rows == rows;
        *answer = Answer { at: now_ms(), rows };
        let back = b.silent.iter().any(|m| m == machine);
        b.silent.retain(|m| m != machine);
        if !same || back {
            b.since.get_or_insert_with(|| (now_ms(), machine.to_string()));
            b.moved.notify_one();
        }
    }

    /// Draw the page that is open anew when what is on it changed. `false` = Slack did not take it.
    async fn draw_changes(&self) -> bool {
        let gate = self.home.lock().unwrap_or_else(|e| e.into_inner()).gate.clone();
        let _one = gate.lock().await;
        let (page, since) = {
            let b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            let Some(page) = b.page.clone() else { return true };
            // Pressed since: that press draws it
            if b.turns.get(&page.user).copied().unwrap_or_default() != page.turn {
                return true;
            }
            // Somebody is typing on it: it is drawn anew when they are done
            if page.shown.asking {
                return true;
            }
            if b.trial.as_ref().is_some_and(|t| now_ms().saturating_sub(t.0) < TRIAL_QUIET_MS) {
                return true;
            }
            (page, b.since.clone())
        };
        if self.owner().as_deref() != Some(page.user.as_str()) {
            return true;
        }
        let view = self.home_view(&page.shown, crate::bridge::thread_lang::person(&page.user)).await;
        if content(&view) == page.content {
            self.home.lock().unwrap_or_else(|e| e.into_inner()).since = None;
            return true;
        }
        let why = since.map_or_else(String::new, |(at, m)| format!("{m} said {} ms ago that its threads changed, ", now_ms().saturating_sub(at)));
        self.publish_page(&page.user, view, &page.shown, page.name.clone(), page.turn, &why).await
    }

    /// Keep the page that is open as things stand, with nobody pressing anything.
    pub async fn keep_home_current(self: Arc<Self>) {
        let moved = {
            let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            b.page = std::fs::read_to_string(self.dir.join(PAGE)).ok().and_then(|s| serde_json::from_str(&s).ok());
            // The restart let go of what was to take the field away
            if let Some(p) = b.page.as_mut().filter(|p| p.shown.asking) {
                p.shown = std::mem::take(&mut p.shown).let_go();
                b.moved.notify_one();
            }
            b.moved.clone()
        };
        loop {
            let _ = tokio::time::timeout(LOOK, moved.notified()).await;
            if !self.draw_changes().await {
                tokio::time::sleep(AGAIN).await;
                moved.notify_one();
            }
            tokio::time::sleep(GAP).await;
        }
    }

    async fn publish(&self, user: &str, view: Value, took: &str) -> bool {
        let blocks = view["blocks"].as_array().map_or(0, Vec::len);
        let start = std::time::Instant::now();
        match self.api.publish_home(user, view).await {
            Ok(()) => {
                rlog("info", &format!("home: drawn for {user} ({blocks} blocks, {took}sent {} ms)", start.elapsed().as_millis()));
                true
            }
            Err(e) => {
                rlog("error", &format!("home: Slack refused the page for {user}: {e}"));
                false
            }
        }
    }

    /// The threads as last read, those of machines that did not answer, and when that was.
    fn threads(&self) -> (Vec<(Row, Option<u64>)>, Vec<(String, u64)>) {
        let b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        let answers = b.answers.clone().unwrap_or_default();
        let silent: Vec<(String, u64)> = b.silent.iter().map(|m| (m.clone(), answers.get(m).map_or(0, |a| a.at))).collect();
        let rows = answers
            .into_iter()
            .flat_map(|(m, a)| {
                let as_of = b.silent.contains(&m).then_some(a.at);
                a.rows.into_iter().map(move |r| (r, as_of))
            })
            .collect();
        (rows, silent)
    }

    async fn home_view(&self, shown: &Shown, lang: crate::i18n::Lang) -> Value {
        let asks = self.asks.lock().await.clone();
        let now = now_ms();
        let (rows, silent) = self.threads();
        let site = self.site(rows.first().map(|(r, _)| r)).await;
        let (mut posts, mut gone) = {
            let b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            (b.posts.clone(), b.gone.clone())
        };
        let mut forest = Forest::without(&gone, rows.clone(), &asks, now);
        let files = self.files();
        let mut asked = Threads::new();
        // Drawn until every link is known to open: once, then with the first message where the newest is
        // gone, then without the threads that have neither
        loop {
            let scene = Scene { forest: &forest, site: &site, now, silent: &silent, posts: &posts, files: files.as_ref(), unsure: Default::default(), bare: Default::default() };
            let mut v = view(crate::i18n::with(lang, || scene.draw(shown)), shown);
            crate::i18n::with(lang, || self.add_trial(&mut v));
            let (unsure, bare) = (scene.unsure.into_inner(), scene.bare.into_inner());
            if !unsure.is_empty() {
                posts.extend(self.look_for(unsure, &forest, ASKS).await);
                continue;
            }
            let bare: Threads = bare.difference(&asked).cloned().collect();
            if bare.is_empty() {
                break v;
            }
            asked.extend(bare.iter().cloned());
            let found = self.look_for_gone(bare, ASKS).await;
            if !found.is_empty() {
                gone.extend(found);
                forest = Forest::without(&gone, rows.clone(), &asks, now);
            }
        }
    }

    /// Learn ahead of a press what a page needs from Slack: whether the threads can be linked to, and which
    /// are gone. All of them, for the calendar counts more than it lists.
    async fn get_ready(&self) {
        self.read_threads(true).await;
        let now = now_ms();
        let (rows, ..) = self.threads();
        self.site(rows.first().map(|(r, _)| r)).await;
        let asks = self.asks.lock().await.clone();
        let gone = self.home.lock().unwrap_or_else(|e| e.into_inner()).gone.clone();
        let forest = Forest::without(&gone, rows, &asks, now);
        // Only those at the top are listed
        let rows: Vec<&Row> = forest.roots.iter().map(|i| &forest.nodes[*i].row).collect();
        // The newest message, then the first one where that is gone
        for _ in 0..2 {
            let posts = self.home.lock().unwrap_or_else(|e| e.into_inner()).posts.clone();
            let unsure = rows.iter().filter_map(|r| links_to(r, &posts).err()).collect();
            self.look_for(unsure, &forest, READY_ASKS).await;
        }
        let posts = self.home.lock().unwrap_or_else(|e| e.into_inner()).posts.clone();
        let bare = rows.iter().filter(|r| links_to(r, &posts) == Ok(None)).map(|r| (r.channel.clone(), r.ts.clone())).collect();
        self.look_for_gone(bare, READY_ASKS).await;
    }

    /// Those of `threads` that Slack says it has no message of, kept in [`GONE`]. The two messages on record
    /// being deleted does not mean that: others may be left. Nor does no answer, or a channel out of reach.
    async fn look_for_gone(&self, threads: Threads, at_once: usize) -> Threads {
        use futures_util::StreamExt;
        let found: Threads = futures_util::stream::iter(threads)
            .map(|(c, ts)| async move {
                let gone = tokio::time::timeout(WAIT, self.api.thread_root_gone(&c, &ts)).await == Ok(true);
                gone.then_some((c, ts))
            })
            .buffer_unordered(at_once)
            .filter_map(std::future::ready)
            .collect()
            .await;
        if !found.is_empty() {
            for (c, ts) in &found {
                rlog("info", &format!("home: {c}:{ts} has no message left in Slack, so it is not listed"));
            }
            let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            b.gone.extend(found.iter().cloned());
            if let Ok(text) = serde_json::to_string(&b.gone)
                && let Err(e) = crate::state_dir::write_atomic_mode(&self.dir.join(GONE), &text, Some(0o600))
            {
                rlog("error", &format!("home: {GONE} save failed: {e}"));
            }
        }
        found
    }

    /// The workspace's address, which every link starts with. Asked of Slack once, for one message.
    async fn site(&self, any: Option<&Row>) -> String {
        if let Some(s) = self.home.lock().unwrap_or_else(|e| e.into_inner()).site.clone() {
            return s;
        }
        let Some(r) = any else { return String::new() };
        let site = match self.api.get_permalink(&r.channel, &r.ts).await {
            Ok(link) => link.split_once("/archives/").map(|(s, _)| s.to_string()),
            Err(e) => {
                rlog("info", &format!("home: no link for {}:{}: {e}", r.channel, r.ts));
                None
            }
        };
        if let Some(s) = &site {
            self.home.lock().unwrap_or_else(|e| e.into_inner()).site = Some(s.clone());
        }
        // Slack's own address for any workspace: it finds the reader's
        site.unwrap_or_else(|| "https://slack.com".into())
    }

    /// Whether Slack has these messages. When it does not say in time, the first message of a thread is
    /// taken to be there and any other not to be, for this once.
    async fn look_for(&self, posts: Threads, forest: &Forest, at_once: usize) -> Posts {
        use futures_util::StreamExt;
        let asked = futures_util::stream::iter(posts)
            .map(|(c, ts)| async move {
                let got = tokio::time::timeout(WAIT, self.api.has_message(&c, &ts)).await.ok().flatten();
                ((c, ts), got)
            })
            .buffer_unordered(at_once)
            .collect::<Vec<_>>()
            .await;
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        if b.posts.len() > 20_000 {
            b.posts.clear();
        }
        asked
            .into_iter()
            .map(|(post, got)| {
                if let Some(there) = got {
                    b.posts.insert(post.clone(), there);
                }
                let first = || forest.nodes.iter().any(|n| (&n.row.channel, &n.row.ts) == (&post.0, &post.1));
                let there = got.unwrap_or_else(first);
                (post, there)
            })
            .collect()
    }

    /// A message was deleted: whether Slack still has something there is asked again. (The first message
    /// of a thread with answers leaves a mark that can be linked to.)
    pub(crate) fn post_deleted(&self, event: &Value) {
        let Some(c) = event["channel"].as_str() else { return };
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        // That mark goes with the last of the answers
        for ts in [&event["deleted_ts"], &event["previous_message"]["thread_ts"]].into_iter().filter_map(|v| v.as_str()) {
            b.posts.remove(&(c.to_string(), ts.to_string()));
        }
    }

    /// Ask every machine how its threads stand, unless that was just done.
    async fn read_threads(&self, afresh: bool) {
        {
            let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            if b.answers.is_none() {
                b.answers = Some(std::fs::read_to_string(self.dir.join(FILE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default());
                let gone: Threads = std::fs::read_to_string(self.dir.join(GONE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
                b.gone.extend(gone);
            }
            if !afresh && now_ms().saturating_sub(b.read_at) < FRESH_MS {
                return;
            }
        }
        let started = now_ms();
        let others = self.links.connected().into_iter().filter(|m| *m != self.self_id);
        let asked = futures_util::future::join_all(others.map(|m| async move {
            let got = self.read_on_within(&m, WAIT, |req_id| link::LinkFrame::ReadThreads { req_id }).await;
            (m, got)
        }));
        // This machine's own are read right here, not through its own queues
        let own = async {
            let read = self.threads_here.clone()?;
            tokio::task::spawn_blocking(move || read()).await.ok()
        };
        let (mut got, own) = tokio::join!(asked, own);
        got.push((self.self_id.clone(), own));
        let known: Vec<String> = self.access().machines.keys().cloned().collect();
        let now = now_ms();
        let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
        let mut answers = b.answers.take().unwrap_or_default();
        let mut answered = Vec::new();
        for (m, v) in got {
            if let Some(rows) = v.and_then(|v| serde_json::from_value::<Vec<Row>>(v["rows"].clone()).ok()) {
                // What it said by itself in the meantime is newer than its answer
                if answers.get(&m).is_none_or(|a| a.at < started) {
                    answers.insert(m.clone(), Answer { at: now, rows });
                }
                answered.push(m);
            }
        }
        // A machine taken off the fleet is gone, with its threads
        answers.retain(|m, _| answered.contains(m) || known.contains(m));
        b.silent = known.into_iter().chain([self.self_id.clone()]).filter(|m| !answered.contains(m)).collect();
        b.silent.sort();
        b.silent.dedup();
        b.read_at = now;
        if let Ok(text) = serde_json::to_string(&answers)
            && let Err(e) = crate::state_dir::write_atomic_mode(&self.dir.join(FILE), &text, Some(0o600))
        {
            rlog("error", &format!("home: {FILE} save failed: {e}"));
        }
        b.answers = Some(answers);
    }

    pub async fn drive_home(self: Arc<Self>) {
        // The machines connect again in the first seconds after a start
        let mut wait = std::time::Duration::from_secs(5);
        let connected = || {
            let mut m = self.links.connected();
            m.sort();
            m
        };
        let mut there = connected();
        loop {
            // A machine that came or went is on the page too. One that restarts is back in a moment
            let until = tokio::time::Instant::now() + wait;
            while tokio::time::Instant::now() < until {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                let now = connected();
                if now != std::mem::replace(&mut there, now.clone()) {
                    break;
                }
            }
            self.get_ready().await;
            self.home_moved();
            wait = ROUND;
        }
    }
}

#[cfg(test)]
mod tests;
