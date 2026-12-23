//! The bot's Home in Slack: every thread by what it waits for, and the finished ones by day.
//!
//! Slack gives an app one Home tab and no way to name more, so the two screens are switched by the
//! buttons on top. The first lists the threads in four groups — waiting for the Owner, to be checked
//! by the Owner, being worked on, finished — as a list or as a board with one column per group. The
//! second has a month's calendar with the number finished on each day; a day or a week narrows the
//! list under it. In both, a thread another thread asked for is under the one that asked (➕).
//!
//! **Read afresh each time it is opened**: every machine is asked how its threads stand
//! ([`link::LinkFrame::ReadThreads`]); one that is away is shown as it last answered, and said to be
//! ([`FILE`]). A press redraws from what was just read. What the screen is showing (which screen, page,
//! day, opened rows) travels in the view's own `private_metadata`, so nothing is kept here for it.
//!
//! **Only the Owner sees it**: a Home is one person's, and anyone else in the workspace can open the
//! bot's. They get a line saying so, with no thread named.

use super::*;
use crate::bridge::state::{AskState, AskedFrom};
use crate::clock::WallClock;
use chrono::{Datelike, Days, Months, NaiveDate};
use serde_json::{Value, json};

/// What each machine last answered, for when it is away.
const FILE: &str = "home-threads.json";
/// Every button and menu here has an `action_id` starting with this.
pub const ACTION: &str = "home:";
/// How long a press may be answered from the last reading.
const FRESH_MS: u64 = 60_000;
/// How long a machine is waited for before it is shown as it last answered.
const WAIT: std::time::Duration = if cfg!(test) { std::time::Duration::from_millis(200) } else { std::time::Duration::from_secs(4) };
/// How often the machines are read with nobody looking, so one that goes away is not shown as of days ago.
const ROUND: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// Slack's limit on a Home's blocks.
const MAX_BLOCKS: usize = 100;
/// Threads of each group on the first page of the list, of one group's own page, and of a column.
const FEW: usize = 8;
const MANY: usize = 25;
const COLUMN: usize = 10;
/// Slack's limit on one section's text, in characters, with room to spare.
const SECTION_MAX: usize = 2_800;
/// Rows kept open at most: they are carried in the view's metadata (3,000 characters).
const OPEN_MAX: usize = 100;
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
    /// Since when (ms); for a finished thread, when it was finished.
    pub since: u64,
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
    /// `https://<workspace>.slack.com`, once a link told it.
    site: Option<String>,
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
    const ALL: [Group; 4] = [Group::Owner, Group::Check, Group::Working, Group::Done];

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
    fn text(self) -> String {
        match self {
            Why::Permission => crate::t!("needs a permission", "許可待ち"),
            Why::Choice => crate::t!("needs a choice", "選択待ち"),
            Why::Question => crate::t!("waiting for your reply", "返事待ち"),
            Why::Failed => crate::t!("stopped by a failure", "失敗して停止"),
            Why::Ended => crate::t!("ended with exit", "途中で終了"),
            Why::Over => crate::t!("work finished", "作業は終了"),
            Why::Working => crate::t!("working", "作業中"),
            Why::BelowAsks => crate::t!("a thread it asked needs you", "依頼先が返事・許可待ち"),
            Why::Below => crate::t!("waiting for the threads it asked", "依頼先の返事待ち"),
            Why::Done => crate::t!("done", "完了"),
            Why::Answered => crate::t!("answered", "返事済み"),
            Why::AskedBack => crate::t!("asked the thread above", "依頼元に質問中"),
        }
    }
}

#[derive(Clone, Debug)]
struct Node {
    row: Row,
    group: Group,
    why: Why,
    /// Its machine did not answer: this is how it stood at this time.
    as_of: Option<u64>,
    kids: Vec<usize>,
}

#[derive(Debug, Default)]
struct Forest {
    nodes: Vec<Node>,
    /// The threads no other listed thread asked for, newest first.
    roots: Vec<usize>,
}

impl Forest {
    fn of(rows: Vec<(Row, Option<u64>)>, asks: &HashMap<String, (String, AskedFrom)>, now: u64) -> Forest {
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
        let parents: Vec<Option<usize>> = latest
            .values()
            .map(|(row, _)| {
                let by = ask_of(row).map(|a| (a.channel.clone(), a.thread_ts.clone())).or_else(|| row.asked_by.clone())?;
                index.get(&by).copied()
            })
            .collect();
        let mut f = Forest::default();
        for (row, as_of) in latest.into_values() {
            let (group, why) = own_place(&row, ask_of(&row), now);
            f.nodes.push(Node { row, group, why, as_of, kids: Vec::new() });
        }
        for (i, parent) in parents.iter().enumerate() {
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
        // A thread whose own work is over is still under way while one it asked is
        let own: Vec<(Group, Why, u64)> = f.nodes.iter().map(|n| (n.group, n.why, n.row.since)).collect();
        for i in 0..f.nodes.len() {
            let below: Vec<(Group, Why, u64)> = f.below(i).into_iter().map(|(_, k)| own[k]).collect();
            // Nor may a question further down be missed because the thread on top is busy or over. A
            // failure below is left to the thread that asked, which is told of it
            let asks = below.iter().filter(|(g, w, _)| *g == Group::Owner && *w != Why::Failed).map(|(_, _, t)| *t).min();
            let n = &mut f.nodes[i];
            if let Some(t) = asks.filter(|_| matches!(n.group, Group::Check | Group::Working)) {
                (n.group, n.why, n.row.since) = (Group::Owner, Why::BelowAsks, t);
            } else if n.why == Why::Over && below.iter().any(|(g, _, _)| *g == Group::Working) {
                (n.group, n.why) = (Group::Working, Why::Below);
            }
        }
        let since: Vec<u64> = f.nodes.iter().map(|n| n.row.since).collect();
        f.roots.sort_by_key(|i| std::cmp::Reverse(since[*i]));
        f
    }

    /// Every thread under `i`, in tree order, with its depth (0 = asked by `i` itself).
    fn below(&self, i: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut todo: Vec<(usize, usize)> = self.nodes[i].kids.iter().rev().map(|k| (0, *k)).collect();
        while let Some((depth, k)) = todo.pop() {
            out.push((depth, k));
            todo.extend(self.nodes[k].kids.iter().rev().map(|n| (depth + 1, *n)));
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
    /// The finished threads by day, not the threads by state.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    done: bool,
    /// The board, not the list.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    board: bool,
    /// One group's own page ([`Group::code`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// The first thread shown, counted from 0.
    #[serde(skip_serializing_if = "is_first")]
    from: usize,
    /// The calendar's month, by its first day. `None` = this month.
    #[serde(skip_serializing_if = "Option::is_none")]
    month: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    day: Option<NaiveDate>,
    /// By its Sunday.
    #[serde(skip_serializing_if = "Option::is_none")]
    week: Option<NaiveDate>,
    /// The threads opened with ➕, the latest last.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    open: Vec<String>,
}

fn is_first(n: &usize) -> bool {
    *n == 0
}

fn first_of(d: NaiveDate) -> NaiveDate {
    d.with_day(1).unwrap_or(d)
}

fn sunday_of(d: NaiveDate) -> NaiveDate {
    d - Days::new(u64::from(d.weekday().num_days_from_sunday()))
}

impl Shown {
    fn of(metadata: &str) -> Shown {
        serde_json::from_str(metadata).unwrap_or_default()
    }

    /// What it shows after a press of `action` (without [`ACTION`]) with `value`.
    fn press(mut self, action: &str, value: &str) -> Shown {
        let date = value.parse::<NaiveDate>().ok();
        match action {
            "state" => Shown { board: self.board, open: self.open, ..Default::default() },
            "done" => Shown { done: true, board: self.board, open: self.open, ..Default::default() },
            "list" => Shown { open: self.open, ..Default::default() },
            "board" => Shown { board: true, open: self.open, ..Default::default() },
            "group" => Shown { group: Some(value.to_string()), open: self.open, ..Default::default() },
            "from" => Shown { from: value.parse().unwrap_or(0), ..self },
            "month" => Shown { month: date.map(first_of), day: None, week: None, from: 0, ..self },
            // A second press on the chosen day or week takes the choice back
            "day" => Shown { day: date.filter(|d| self.day != Some(*d)), week: None, month: date.map(first_of).or(self.month), from: 0, ..self },
            "week" => {
                let week = date.map(sunday_of).filter(|w| self.week != Some(*w));
                Shown { week, day: None, from: 0, ..self }
            }
            "all" => Shown { day: None, week: None, from: 0, ..self },
            "open" => {
                match self.open.iter().position(|t| t == value) {
                    Some(i) => drop(self.open.remove(i)),
                    None => self.open.push(value.to_string()),
                }
                let over = self.open.len().saturating_sub(OPEN_MAX);
                self.open.drain(..over);
                self
            }
            _ => self,
        }
    }
}

// ── drawing ─────────────────────────────────────────────────────────────────

/// What drawing needs besides what is shown.
struct Scene<'a> {
    forest: &'a Forest,
    site: &'a str,
    now: u64,
    read_at: u64,
    /// Machines that did not answer, and when they last did (0 = never).
    silent: &'a [(String, u64)],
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

fn actions(elements: Vec<Value>) -> Value {
    json!({"type": "actions", "elements": elements})
}

fn header(text: String) -> Value {
    json!({"type": "header", "text": {"type": "plain_text", "text": text, "emoji": true}})
}

fn section(text: String) -> Value {
    json!({"type": "section", "text": {"type": "mrkdwn", "text": text}})
}

fn context(text: String) -> Value {
    json!({"type": "context", "elements": [{"type": "mrkdwn", "text": text}]})
}

/// A thread's name as plain words: Slack's markup for people and links is not shown raw.
fn plain_title(raw: &str) -> String {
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
    let out = out.trim_matches(['*', '_', '`', '#', ' ']).to_string();
    match out.is_empty() {
        true => crate::t!("(no title)", "(題名なし)"),
        false => crate::text::truncate_chars(&out, 60),
    }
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
    let year = if day.year() == today.year() { String::new() } else { crate::t!(", {}", "{}年", day.year()) };
    let d = date_words(day, false);
    crate::t!("{d}{year} {t}", "{year}{d} {t}")
}

impl Scene<'_> {
    fn node(&self, i: usize) -> &Node {
        &self.forest.nodes[i]
    }

    /// The thread's link: its newest message from a person, so a long thread opens where the talk is.
    fn link(&self, r: &Row) -> String {
        let at = r.last_ts.as_deref().unwrap_or(&r.ts);
        let base = format!("{}/archives/{}/p{}", self.site, r.channel, at.replace('.', ""));
        if at == r.ts { base } else { format!("{base}?thread_ts={}&cid={}", r.ts, r.channel) }
    }

    fn place(&self, r: &Row) -> String {
        if crate::chat::slack::SlackId::is_dm(&r.channel) { crate::t!("Direct message", "DM") } else { format!("<#{}>", r.channel) }
    }

    /// Why and since when.
    fn standing(&self, n: &Node) -> String {
        let t = time_words(n.row.since, self.now);
        let why = n.why.text();
        let mut s = match n.why {
            Why::Done => crate::t!("done {t}", "{t} に完了"),
            Why::Over => crate::t!("work finished {t}", "{t} に作業終了"),
            Why::Ended => crate::t!("ended with exit {t}", "{t} に途中で終了"),
            Why::Answered => crate::t!("answered {t}", "{t} に返事済み"),
            _ => crate::t!("{why} since {t}", "{why}・{t} から"),
        };
        if let Some(at) = n.as_of.filter(|_| n.why != Why::Done) {
            let at = time_words(at, self.now);
            s.push_str(&crate::t!(" · machine offline (as of {at})", "・マシンがオフライン({at} の記録)"));
        }
        s
    }

    /// A thread's rows in a list: itself, and when opened, those below it.
    fn thread(&self, i: usize, open: bool) -> Vec<Value> {
        let n = self.node(i);
        let below = self.forest.below(i);
        let title = esc(&plain_title(&n.row.title));
        let meta = format!("{}{}{}", self.place(&n.row), crate::t!(" · ", "・"), self.standing(n));
        let mut row = section(format!("*<{}|{title}>*\n{meta}", self.link(&n.row)));
        if below.is_empty() {
            return vec![row];
        }
        let count = below.len();
        let label = if open { crate::t!("➖ Close", "➖ 閉じる") } else { crate::t!("➕ Asked {count}", "➕ 依頼先 {count}") };
        row["accessory"] = button(label, "open", &n.row.ts, false);
        let mut out = vec![row];
        if open {
            let mut text = String::new();
            for (depth, k) in below {
                let n = self.node(k);
                let line = format!(
                    "{}┗ {} <{}|{}>  {}{}{}\n",
                    "\u{2003}".repeat(depth.min(6)),
                    n.group.dot(),
                    self.link(&n.row),
                    esc(&plain_title(&n.row.title)),
                    self.place(&n.row),
                    crate::t!(" · ", "・"),
                    self.standing(n)
                );
                if text.chars().count() + line.chars().count() > SECTION_MAX {
                    out.push(section(std::mem::take(&mut text)));
                }
                text.push_str(&line);
            }
            out.push(section(text));
        }
        out
    }

    /// The threads from `from` on, at most `limit` and as many as fit in `room` blocks (always one, cut
    /// to fit), and the buttons to the rest.
    fn page(&self, threads: &[usize], from: usize, limit: usize, room: usize, open: &[String]) -> Vec<Value> {
        let from = if from < threads.len() { from } else { 0 };
        let mut out: Vec<Value> = Vec::new();
        let mut next = from;
        for i in threads.iter().skip(from).take(limit) {
            let mut rows = self.thread(*i, open.contains(&self.node(*i).row.ts));
            if out.len() + rows.len() > room {
                if next > from {
                    break;
                }
                rows.truncate(room.saturating_sub(1));
                rows.push(context(crate::t!("The rest does not fit here. Open the thread to see it.", "残りはここに入りきりません。スレッドを開いて見てください。")));
            }
            out.extend(rows);
            next += 1;
        }
        let mut nav = Vec::new();
        if from > 0 {
            nav.push(button(crate::t!("← Previous", "← 前へ"), "from", from.saturating_sub(limit).to_string(), false));
        }
        if next < threads.len() {
            let left = threads.len() - next;
            nav.push(button(crate::t!("{left} more →", "次へ(残り {left} 件)→"), "from", next.to_string(), false));
        }
        if !nav.is_empty() {
            out.push(actions(nav));
        }
        out
    }

    fn draw(&self, s: &Shown) -> Vec<Value> {
        let mut out = vec![actions(vec![
            button(crate::t!("Status", "状態"), "state", "", !s.done),
            button(crate::t!("Done by day", "完了した日"), "done", "", s.done),
            button(crate::t!("Refresh", "更新"), "refresh", "", false),
        ])];
        if s.done { self.draw_done(s, &mut out) } else { self.draw_state(s, &mut out) }
        out
    }

    /// When this was read, and the machines it could not be read from.
    fn as_of(&self) -> Value {
        let (t, zone) = (WallClock::here(self.read_at).hhmm(), crate::clock::zone_abbrev_at(self.read_at));
        let day = date_words(day_of(self.read_at), false);
        let mut s = crate::t!("As of {day} {t} {zone}", "{day} {t} {zone} の状態");
        for (m, at) in self.silent {
            let m = esc(m);
            s.push_str(&match at {
                0 => crate::t!(" · {m} did not answer, so its threads are not here", "・{m} は応答が無く、そのスレッドは出ていません"),
                _ => {
                    let at = time_words(*at, self.now);
                    crate::t!(" · {m} is offline (as of {at})", "・{m} はオフライン({at} の記録)")
                }
            });
        }
        context(s)
    }

    fn draw_state(&self, s: &Shown, out: &mut Vec<Value>) {
        out.push(actions(vec![
            button(crate::t!("List", "一覧"), "list", "", !s.board),
            button(crate::t!("Board", "カンバン"), "board", "", s.board),
        ]));
        out.push(self.as_of());
        let groups: Vec<(Group, Vec<usize>)> = Group::ALL.iter().map(|g| (*g, self.forest.roots_in(*g, self.now))).collect();
        if s.board {
            self.draw_board(&groups, s.from, out);
            return;
        }
        // One group's own page
        if let Some((g, threads)) = s.group.as_deref().and_then(|c| groups.iter().find(|(g, _)| g.code() == c)) {
            out.push(actions(vec![button(crate::t!("← All statuses", "← 全部の状態"), "list", "", false)]));
            out.push(header(group_title(*g, threads.len())));
            if *g == Group::Check {
                out.push(check_hint());
            }
            let room = MAX_BLOCKS - out.len() - 1;
            out.extend(self.page(threads, s.from, MANY, room, &s.open));
            return;
        }
        for (n, (g, threads)) in groups.iter().enumerate() {
            out.push(header(group_title(*g, threads.len())));
            if threads.is_empty() {
                out.push(context(crate::t!("None", "ありません")));
                continue;
            }
            if *g == Group::Check {
                out.push(check_hint());
            }
            // What the groups after this one need at least: a heading, a thread and a button each
            let later = (Group::ALL.len() - n - 1) * (FEW / 2 + 3);
            let room = (MAX_BLOCKS - out.len()).saturating_sub(later + 1);
            let mut shown = 0;
            let start = out.len();
            for i in threads.iter().take(FEW) {
                let rows = self.thread(*i, s.open.contains(&self.node(*i).row.ts));
                if out.len() - start + rows.len() > room {
                    break;
                }
                out.extend(rows);
                shown += 1;
            }
            if shown < threads.len() {
                let left = threads.len() - shown;
                out.push(actions(vec![button(crate::t!("See {left} more", "残り {left} 件を見る"), "group", g.code(), false)]));
            }
        }
    }

    /// One column per group, a thread in each cell.
    fn draw_board(&self, groups: &[(Group, Vec<usize>)], from: usize, out: &mut Vec<Value>) {
        let most = groups.iter().map(|(_, t)| t.len()).max().unwrap_or(0);
        let from = if from < most { from } else { 0 };
        let rich = |els: Vec<Value>| json!({"type": "rich_text", "elements": [{"type": "rich_text_section", "elements": els}]});
        let text = |t: String| json!({"type": "text", "text": t});
        let mut rows = vec![Value::Array(
            groups
                .iter()
                .map(|(g, t)| rich(vec![json!({"type": "text", "text": group_title(*g, t.len()), "style": {"bold": true}})]))
                .collect(),
        )];
        for at in from..most.min(from + COLUMN) {
            rows.push(Value::Array(
                groups
                    .iter()
                    .map(|(_, threads)| {
                        let Some(i) = threads.get(at) else { return rich(vec![text(" ".into())]) };
                        let n = self.node(*i);
                        let place = match crate::chat::slack::SlackId::is_dm(&n.row.channel) {
                            true => text(crate::t!("Direct message", "DM")),
                            false => json!({"type": "channel", "channel_id": n.row.channel}),
                        };
                        let mut tail = format!("\n{}", self.standing(n));
                        let below = self.forest.below(*i).len();
                        if below > 0 {
                            tail.push_str(&crate::t!("\nAsked {below}", "\n依頼先 {below}"));
                        }
                        rich(vec![json!({"type": "link", "url": self.link(&n.row), "text": plain_title(&n.row.title)}), text("\n".into()), place, text(tail)])
                    })
                    .collect(),
            ));
        }
        out.push(json!({"type": "table", "rows": rows, "column_settings": vec![json!({"is_wrapped": true}); groups.len()]}));
        let mut nav = Vec::new();
        if from > 0 {
            nav.push(button(crate::t!("← Previous", "← 前へ"), "from", from.saturating_sub(COLUMN).to_string(), false));
        }
        if from + COLUMN < most {
            nav.push(button(crate::t!("Next {COLUMN} rows →", "次の {COLUMN} 行 →"), "from", (from + COLUMN).to_string(), false));
        }
        if !nav.is_empty() {
            out.push(actions(nav));
        }
    }

    fn draw_done(&self, s: &Shown, out: &mut Vec<Value>) {
        let finished = self.forest.finished();
        let this = first_of(day_of(self.now));
        let month = s.month.unwrap_or(this);
        let (before, after) = (month - Months::new(1), month + Months::new(1));
        let month_name = |m: NaiveDate| {
            let en = m.format("%B %Y").to_string();
            let (y, mo) = (m.year(), m.month());
            crate::t!("{en}", "{y}年{mo}月")
        };
        let mut nav = vec![button(format!("← {}", month_name(before)), "month", before.to_string(), false)];
        if month != this {
            nav.push(button(crate::t!("This month", "今月"), "month", this.to_string(), false));
        }
        if month < this {
            nav.push(button(format!("{} →", month_name(after)), "month", after.to_string(), false));
        }
        out.push(self.as_of());
        out.push(header(month_name(month)));
        out.push(actions(nav));
        out.push(self.calendar(&finished, month, s));
        out.push(context(crate::t!(
            "In brackets: threads done that day, not counting the ones they asked. Press a day or a week to list only those.",
            "( ) は、その日に完了した件数(依頼先は数えません)。日付や週を押すと、その分だけの一覧になります。"
        )));

        // Works where the calendar's buttons do not
        let last = after - Days::new(1);
        let mut pick = json!({
            "type": "datepicker",
            "action_id": format!("{ACTION}day"),
            "placeholder": {"type": "plain_text", "text": crate::t!("Pick a day", "日付を選ぶ")},
        });
        if let Some(d) = s.day {
            pick["initial_date"] = d.to_string().into();
        }
        let week_words = |w: NaiveDate| {
            let (a, b) = (date_words(w, false), date_words(w + Days::new(6), false));
            crate::t!("{a} – {b}", "{a}〜{b}")
        };
        let option = |w: NaiveDate| json!({"text": {"type": "plain_text", "text": week_words(w)}, "value": w.to_string()});
        let mut weeks: Vec<NaiveDate> = sunday_of(month).iter_weeks().take_while(|w| *w <= last).collect();
        weeks.extend(s.week.filter(|w| !weeks.contains(w)));
        let mut week = json!({
            "type": "static_select",
            "action_id": format!("{ACTION}week"),
            "placeholder": {"type": "plain_text", "text": crate::t!("Pick a week", "週を選ぶ")},
            "options": weeks.iter().map(|w| option(*w)).collect::<Vec<_>>(),
        });
        if let Some(w) = s.week {
            week["initial_option"] = option(w);
        }
        let mut row = vec![pick, week];
        if s.day.is_some() || s.week.is_some() {
            row.push(button(crate::t!("Show the whole month", "絞り込みを解く"), "all", "", false));
        }
        out.push(json!({"type": "actions", "elements": row}));

        let (what, first, last) = match (s.day, s.week) {
            (Some(d), _) => (date_words(d, true), d, d),
            (None, Some(w)) => (week_words(w), w, w + Days::new(6)),
            (None, None) => (month_name(month), month, last),
        };
        let threads: Vec<usize> = finished.iter().filter(|(d, _)| (first..=last).contains(d)).map(|(_, i)| *i).collect();
        let n = threads.len();
        out.push(header(crate::t!("✅ Done, {what}: {n}", "✅ {what}に完了 {n}件")));
        if threads.is_empty() {
            out.push(context(crate::t!("None", "ありません")));
            return;
        }
        let room = MAX_BLOCKS - out.len() - 1;
        out.extend(self.page(&threads, s.from, MANY, room, &s.open));
    }

    /// The month as a table: a week a row, a button on each day something was finished.
    fn calendar(&self, finished: &[(NaiveDate, usize)], month: NaiveDate, s: &Shown) -> Value {
        let cell = |t: String| json!({"type": "raw_text", "text": t});
        let press = |b: Value| {
            let text = b["text"]["text"].clone();
            json!({"type": "action_cell", "element": b, "fallback": {"type": "raw_text", "text": text}})
        };
        let count = |d: NaiveDate| finished.iter().filter(|(x, _)| *x == d).count();
        let days = match crate::i18n::lang() {
            crate::i18n::Lang::Ja => ["週", "日", "月", "火", "水", "木", "金", "土"],
            crate::i18n::Lang::En => ["Week", "Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"],
        };
        let mut rows = vec![Value::Array(days.iter().map(|d| cell(d.to_string())).collect())];
        let end = month + Months::new(1);
        for w in sunday_of(month).iter_weeks().take_while(|w| *w < end) {
            let (m, d) = (w.month(), w.day());
            let mut row = vec![press(button(crate::t!("{m}/{d}–", "{m}/{d}〜"), "week", w.to_string(), s.week == Some(w)))];
            for day in w.iter_days().take(7) {
                // A neighbouring month's days say which month, so a week's row adds up to its list
                let d = if day.month() == month.month() { day.day().to_string() } else { format!("{}/{}", day.month(), day.day()) };
                row.push(match count(day) {
                    0 => cell(d),
                    n => press(button(format!("{d} ({n})"), "day", day.to_string(), s.day == Some(day))),
                });
            }
            rows.push(Value::Array(row));
        }
        json!({
            "type": "data_table",
            "caption": crate::t!("Threads done on each day", "日付ごとの完了件数"),
            "page_size": rows.len() - 1,
            "rows": rows,
        })
    }
}

// ── opening and pressing ────────────────────────────────────────────────────

/// How a thread leaves "ready for your check".
fn check_hint() -> Value {
    context(crate::t!("Claude's work is over. Write `done` in a thread to mark it done.", "Claude の作業は終わっています。スレッドに `done` と書くと完了になります。"))
}

fn view(blocks: Vec<Value>, shown: &Shown) -> Value {
    json!({
        "type": "home",
        "private_metadata": serde_json::to_string(shown).unwrap_or_default(),
        "blocks": blocks,
    })
}

/// What a press chose: the button's value, the option of a menu, or the date of a date picker.
fn chosen(action: &Value) -> String {
    [&action["value"], &action["selected_option"]["value"], &action["selected_date"]]
        .iter()
        .find_map(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

impl Fleet {
    /// Whether `action` was pressed on the Home. When it was, it is answered (off the event loop).
    pub(crate) fn take_home_press(self: &Arc<Self>, action: &Value, body: &Value) -> bool {
        let Some(name) = action["action_id"].as_str().and_then(|a| a.strip_prefix(ACTION)) else {
            return false;
        };
        let shown = Shown::of(body["view"]["private_metadata"].as_str().unwrap_or_default()).press(name, &chosen(action));
        let user = body["user"]["id"].as_str().unwrap_or_default().to_string();
        let (fleet, afresh) = (self.clone(), name == "refresh");
        tokio::spawn(async move { fleet.show_home(&user, shown, afresh).await });
        true
    }

    /// The bot's page was opened. Only its Home tab is ours to draw (the event comes for the others too).
    pub(crate) fn on_home_opened(self: &Arc<Self>, event: &Value) {
        if event["tab"].as_str() != Some("home") {
            return;
        }
        let shown = Shown { from: 0, group: None, ..Shown::of(event["view"]["private_metadata"].as_str().unwrap_or_default()) };
        let user = event["user"].as_str().unwrap_or_default().to_string();
        let fleet = self.clone();
        tokio::spawn(async move { fleet.show_home(&user, shown, true).await });
    }

    async fn show_home(&self, user: &str, shown: Shown, afresh: bool) {
        if user.is_empty() {
            return;
        }
        let lang = crate::bridge::thread_lang::usual();
        let start = std::time::Instant::now();
        let view = if self.owner().as_deref() == Some(user) {
            self.home_view(&shown, afresh, lang).await
        } else {
            let said = crate::i18n::with(lang, || crate::t!("Only the Owner of this agentgw can see its threads here.", "ここにスレッドが出るのは、この agentgw の Owner だけです。"));
            view(vec![section(said)], &Shown::default())
        };
        let blocks = view["blocks"].as_array().map_or(0, Vec::len);
        match self.api.publish_home(user, view).await {
            Ok(()) => rlog("info", &format!("home: drawn for {user} ({blocks} blocks, {} ms)", start.elapsed().as_millis())),
            Err(e) => rlog("error", &format!("home: Slack refused the page for {user}: {e}")),
        }
    }

    async fn home_view(&self, shown: &Shown, afresh: bool, lang: crate::i18n::Lang) -> Value {
        self.read_threads(afresh).await;
        let asks = self.asks.lock().await.clone();
        let now = now_ms();
        let (rows, silent, read_at) = {
            let b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            let answers = b.answers.clone().unwrap_or_default();
            let silent: Vec<(String, u64)> = b.silent.iter().map(|m| (m.clone(), answers.get(m).map_or(0, |a| a.at))).collect();
            let rows: Vec<(Row, Option<u64>)> = answers
                .into_iter()
                .flat_map(|(m, a)| {
                    let as_of = b.silent.contains(&m).then_some(a.at);
                    a.rows.into_iter().map(move |r| (r, as_of))
                })
                .collect();
            (rows, silent, b.read_at)
        };
        let site = self.site(rows.first().map(|(r, _)| r)).await;
        let forest = Forest::of(rows, &asks, now);
        let scene = Scene { forest: &forest, site: &site, now, read_at, silent: &silent };
        view(crate::i18n::with(lang, || scene.draw(shown)), shown)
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

    /// Ask every machine how its threads stand, unless that was just done.
    async fn read_threads(&self, afresh: bool) {
        {
            let mut b = self.home.lock().unwrap_or_else(|e| e.into_inner());
            if b.answers.is_none() {
                b.answers = Some(std::fs::read_to_string(self.dir.join(FILE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default());
            }
            if !afresh && now_ms().saturating_sub(b.read_at) < FRESH_MS {
                return;
            }
        }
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
                answers.insert(m.clone(), Answer { at: now, rows });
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
        loop {
            tokio::time::sleep(ROUND).await;
            self.read_threads(true).await;
        }
    }
}

#[cfg(test)]
mod tests;
