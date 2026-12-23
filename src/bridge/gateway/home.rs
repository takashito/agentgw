//! The bot's Home in Slack: every thread by what it waits for, and the finished ones by day.
//!
//! Slack gives an app one Home tab and no way to name more, so the screens are switched by the
//! buttons on top, in words; what acts on a screen is an icon. The first lists the threads in four groups — waiting for the Owner, to be checked
//! by the Owner, being worked on, finished — as a list or as a board with one column per group, and
//! by channel within each. The
//! second has a month's calendar with the number finished on each day; a day or a week picked from the
//! menu over it narrows the list under it. In both, a thread another thread asked for is under the one that asked (＋).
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
/// Slack's limit on a Home's blocks (it does not count those inside a `layout`).
const MAX_BLOCKS: usize = 100;
/// The lists of one page, in bytes. Slack takes a view of 250 KB.
const BYTES_MAX: usize = 150_000;
/// Threads of each group on the first page of the list (more of those waiting for the Owner), on a page
/// of its own, and in a column of the board.
const FEW: usize = 12;
const FEW_OWNER: usize = 40;
const MANY: usize = 50;
const COLUMN: usize = 20;
/// Slack's limit on the rows of one `layout`.
const LAYOUT_ROWS: usize = 5;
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

    /// The same dot by its name in Slack.
    fn emoji(self) -> &'static str {
        match self {
            Group::Owner => "red_circle",
            Group::Check => "large_yellow_circle",
            Group::Working => "large_blue_circle",
            Group::Done => "white_check_mark",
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
    /// The threads opened with ＋, the latest last.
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
            "done" => Shown { done: true, open: self.open, ..Default::default() },
            "list" => Shown { open: self.open, ..Default::default() },
            "board" => Shown { board: true, open: self.open, ..Default::default() },
            "group" => Shown { group: Some(value.to_string()), open: self.open, ..Default::default() },
            "from" => Shown { from: value.parse().unwrap_or(0), ..self },
            "month" => Shown { month: date.map(first_of), day: None, week: None, from: 0, ..self },
            // `d2026-12-21`, the week `w2026-12-20`, or the whole month
            "pick" => {
                let date = |c: char| value.strip_prefix(c).and_then(|d| d.parse::<NaiveDate>().ok());
                Shown { day: date('d'), week: date('w').map(sunday_of), from: 0, ..self }
            }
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

/// A button that is only a sign, with what it does said to a screen reader.
fn icon(sign: &str, says: String, action: &str, value: String) -> Value {
    let mut b = button(sign.into(), action, value, false);
    b["accessibility_label"] = says.into();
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

fn words(text: String) -> Value {
    json!({"type": "text", "text": text})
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
    // In one piece: a list's lines are short, and a date cut in two is hard to read
    let year = if day.year() == today.year() { String::new() } else { crate::t!(", {}", "{}/", day.year()) };
    let (en, m, d) = (day.format("%b %-d"), day.month(), day.day());
    crate::t!("{en}{year} {t}", "{year}{m}/{d} {t}").replace(' ', "\u{a0}")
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

    /// Why and since when.
    fn standing(&self, n: &Node) -> String {
        let t = time_words(n.row.since, self.now);
        let why = n.why.text();
        let s = match n.why {
            Why::Done => crate::t!("done {t}", "{t} に完了"),
            Why::Over => crate::t!("work finished {t}", "{t} に作業終了"),
            Why::Ended => crate::t!("ended with exit {t}", "{t} に途中で終了"),
            Why::Answered => crate::t!("answered {t}", "{t} に返事済み"),
            _ => crate::t!("{why} since {t}", "{why}・{t} から"),
        };
        self.with_age(n, s)
    }

    /// The same under the group's own heading, which already says the usual reason: only the time then.
    fn when(&self, n: &Node) -> String {
        match n.why {
            Why::Question | Why::Over | Why::Working | Why::Done => self.with_age(n, time_words(n.row.since, self.now)),
            _ => self.standing(n),
        }
    }

    fn with_age(&self, n: &Node, mut s: String) -> String {
        if let Some(at) = n.as_of.filter(|_| n.why != Why::Done) {
            let at = time_words(at, self.now);
            s.push_str(&crate::t!(" · machine offline (as of {at})", "・マシンがオフライン({at} の記録)"));
        }
        s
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

    fn channel_name(&self, channel: &str, heading: bool) -> Value {
        let mut v = match crate::chat::slack::SlackId::is_dm(channel) {
            true => words(crate::t!("Direct message", "DM")),
            false => json!({"type": "channel", "channel_id": channel}),
        };
        if heading {
            v["style"] = json!({"bold": true});
        }
        v
    }

    fn title_link(&self, n: &Node) -> Value {
        json!({"type": "link", "url": self.link(&n.row), "text": plain_title(&n.row.title)})
    }

    fn place(&self, r: &Row) -> String {
        if crate::chat::slack::SlackId::is_dm(&r.channel) { crate::t!("Direct message", "DM") } else { format!("<#{}>", r.channel) }
    }

    /// A thread's rows in a list: the button to those below it on the left, then its title and, when
    /// opened, those below it.
    fn thread(&self, i: usize, open: bool) -> Vec<Value> {
        let row = |left: Value, text: String| {
            let words = json!({"type": "section", "expand": true, "text": {"type": "mrkdwn", "text": text}});
            json!({"items": [{"width": "narrow", "block": left}, {"width": "wide", "block": words}]})
        };
        // Slack takes no empty text
        let blank = || context("\u{200b}".into());
        let n = self.node(i);
        let below = self.forest.below(i);
        let count = below.len();
        let mut left = blank();
        if count > 0 {
            let mut b = button(if open { "－".into() } else { format!("＋ {count}") }, "open", &n.row.ts, false);
            b["accessibility_label"] = match open {
                true => crate::t!("Close the threads it asked", "依頼先を閉じる"),
                false => crate::t!("Show the {count} threads it asked", "依頼先の {count} 件を開く"),
            }
            .into();
            left = actions(vec![b]);
        }
        let mut text = format!("*<{}|{}>*  {}", self.link(&n.row), esc(&plain_title(&n.row.title)), self.when(n));
        let mut out = Vec::new();
        for (depth, k) in below.into_iter().filter(|_| open) {
            let n = self.node(k);
            let line = format!(
                "\n{}┗ {} <{}|{}>  {}{}{}",
                "\u{2003}".repeat(depth.min(6)),
                n.group.dot(),
                self.link(&n.row),
                esc(&plain_title(&n.row.title)),
                self.place(&n.row),
                crate::t!(" · ", "・"),
                self.standing(n)
            );
            if text.chars().count() + line.chars().count() > SECTION_MAX {
                out.push(row(std::mem::replace(&mut left, blank()), std::mem::take(&mut text)));
            }
            text.push_str(&line);
        }
        out.push(row(left, text));
        out
    }

    /// The threads from `from` on, channel by channel: at most `limit` of them, and as many as fit in
    /// `room` blocks and `bytes` (always one). Also how many of them are in it.
    fn list(&self, threads: &[usize], from: usize, limit: usize, room: usize, bytes: &mut usize, open: &[String]) -> (Vec<Value>, usize) {
        let from_here = &threads[from.min(threads.len())..];
        let mut of: HashMap<usize, Vec<Value>> = HashMap::new();
        let mut in_channel: HashMap<&str, usize> = HashMap::new();
        for i in from_here.iter().take(limit) {
            let n = self.node(*i);
            let rows = self.thread(*i, open.contains(&n.row.ts));
            // Twice: the rows, and what an older Slack shows in their place
            let size = 2 * rows.iter().map(|r| r.to_string().len()).sum::<usize>();
            let mut after = in_channel.clone();
            *after.entry(n.row.channel.as_str()).or_default() += rows.len();
            let blocks: usize = after.values().map(|r| 1 + r.div_ceil(LAYOUT_ROWS)).sum();
            if !of.is_empty() && (blocks > room || size > *bytes) {
                break;
            }
            *bytes = bytes.saturating_sub(size);
            in_channel = after;
            of.insert(*i, rows);
        }
        let held = of.len();
        let mut out = Vec::new();
        for (_, says, here) in self.by_channel(&from_here[..held], threads) {
            out.push(section(format!("*{}*{says}", self.place(&self.node(here[0]).row))));
            let rows: Vec<Value> = here.iter().flat_map(|i| of.remove(i).unwrap_or_default()).collect();
            for rows in rows.chunks(LAYOUT_ROWS) {
                let fallback: Vec<&Value> = rows.iter().map(|r| &r["items"][1]["block"]).collect();
                out.push(json!({"type": "layout", "label": crate::t!("Threads", "スレッド"), "rows": rows, "fallback": fallback}));
            }
        }
        (out, held)
    }

    /// One page of a long list, and the buttons to the rest.
    fn page(&self, threads: &[usize], from: usize, room: usize, open: &[String]) -> Vec<Value> {
        let from = if from < threads.len() { from } else { 0 };
        let (mut out, held) = self.list(threads, from, MANY, room - 1, &mut BYTES_MAX.clone(), open);
        let next = from + held;
        let mut nav = Vec::new();
        if from > 0 {
            nav.push(icon("←", crate::t!("Previous", "前へ"), "from", from.saturating_sub(MANY).to_string()));
        }
        if next < threads.len() {
            let left = threads.len() - next;
            nav.push(button(crate::t!("{left} more →", "残り {left} 件 →"), "from", next.to_string(), false));
        }
        if !nav.is_empty() {
            out.push(actions(nav));
        }
        out
    }

    fn draw(&self, s: &Shown) -> Vec<Value> {
        // On one group's own page, "List" is the way back
        let list = !s.done && !s.board && s.group.is_none();
        let mut out = vec![actions(vec![
            button(crate::t!("List", "一覧"), "list", "", list),
            button(crate::t!("Board", "カンバン"), "board", "", s.board && !s.done),
            button(crate::t!("Calendar", "カレンダー"), "done", "", s.done),
            icon("🔄", crate::t!("Refresh", "更新"), "refresh", String::new()),
        ])];
        out.push(self.as_of());
        if s.done { self.draw_done(s, &mut out) } else { self.draw_state(s, &mut out) }
        out
    }

    /// When this was read, and the machines it could not be read from.
    fn as_of(&self) -> Value {
        let (t, zone) = (WallClock::here(self.read_at).hhmm(), crate::clock::zone_abbrev_at(self.read_at));
        let day = date_words(day_of(self.read_at), false);
        let mut s = crate::t!("As of {day} {t} {zone}", "{day} {t} {zone} 時点");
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
        let groups: Vec<(Group, Vec<usize>)> = Group::ALL.iter().map(|g| (*g, self.forest.roots_in(*g, self.now))).collect();
        if s.board {
            self.draw_board(&groups, s.from, out);
            return;
        }
        // One group's own page
        if let Some((g, threads)) = s.group.as_deref().and_then(|c| groups.iter().find(|(g, _)| g.code() == c)) {
            out.push(header(group_title(*g, threads.len())));
            if *g == Group::Check {
                out.push(check_hint());
            }
            if threads.is_empty() {
                out.push(context(crate::t!("None", "ありません")));
                return;
            }
            out.extend(self.page(threads, s.from, MAX_BLOCKS - out.len(), &s.open));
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
            let later = (Group::ALL.len() - n - 1) * (FEW + 4);
            let limit = if *g == Group::Owner { FEW_OWNER } else { FEW };
            let room = MAX_BLOCKS - out.len() - later - 1;
            let (list, held) = self.list(threads, 0, limit, room, &mut bytes, &s.open);
            out.extend(list);
            if held < threads.len() {
                let left = threads.len() - held;
                out.push(actions(vec![button(crate::t!("{left} more →", "残り {left} 件 →"), "group", g.code(), false)]));
            }
        }
    }

    /// Side by side, a column for each group. Slack puts three things in a row at most, so what is being
    /// worked on (mostly little) and what is finished share the last. Not a `table`: a press on a link in
    /// one opens the table larger instead of the thread.
    fn draw_board(&self, groups: &[(Group, Vec<usize>)], from: usize, out: &mut Vec<Value>) {
        let most = groups.iter().map(|(_, t)| t.len()).max().unwrap_or(0);
        let from = if from < most { from } else { 0 };
        let stack = |threads: &[usize]| {
            let here: Vec<usize> = threads.iter().skip(from).take(COLUMN).copied().collect();
            let mut parts: Vec<Value> = Vec::new();
            for (channel, says, here) in self.by_channel(&here, threads) {
                let gap = if parts.is_empty() { "\u{200b}" } else { "\n\u{200b}" };
                parts.push(json!({"type": "rich_text_section", "elements": [words(gap.into()), self.channel_name(channel, true), words(says)]}));
                let items: Vec<Value> = here
                    .iter()
                    .map(|i| self.node(*i))
                    .map(|n| json!({"type": "rich_text_section", "elements": [self.title_link(n), words(format!("  {}", self.when(n)))]}))
                    .collect();
                parts.push(json!({"type": "rich_text_list", "style": "bullet", "elements": items}));
            }
            match parts.is_empty() {
                true if threads.is_empty() => context(crate::t!("None", "ありません")),
                true => context(crate::t!("No more", "続きはありません")),
                false => json!({"type": "rich_text", "elements": parts}),
            }
        };
        let mut columns: Vec<Value> = Vec::new();
        let mut fallback: Vec<Value> = Vec::new();
        for (g, threads) in groups {
            let (title, stack) = (group_title(*g, threads.len()), stack(threads));
            // Slack shows an emoji in a container's plain title as its name (`:red_circle:`)
            let name = title.trim_start_matches(g.dot()).to_string();
            let heading = json!({"type": "rich_text", "elements": [{"type": "rich_text_section", "elements": [
                {"type": "emoji", "name": g.emoji()}, {"type": "text", "text": name, "style": {"bold": true}},
            ]}]});
            fallback.extend([header(title.clone()), stack.clone()]);
            match columns.get_mut(2).and_then(|c| c["block"]["child_blocks"].as_array_mut()) {
                Some(last) => last.extend([header(title), stack]),
                None => columns.push(json!({"block": {
                    "type": "container",
                    "width": "full",
                    "rich_text_title": heading,
                    "child_blocks": [stack],
                }})),
            }
        }
        out.push(json!({"type": "layout", "label": crate::t!("Board", "カンバン"), "rows": [{"items": columns}], "fallback": fallback}));
        let mut nav = Vec::new();
        if from > 0 {
            nav.push(icon("←", crate::t!("Previous", "前へ"), "from", from.saturating_sub(COLUMN).to_string()));
        }
        if from + COLUMN < most {
            let left = most - from - COLUMN;
            nav.push(button(crate::t!("{left} more →", "残り {left} 件 →"), "from", (from + COLUMN).to_string(), false));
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
        let last = after - Days::new(1);
        let week_words = |w: NaiveDate| {
            let (a, b) = (date_words(w, false), date_words(w + Days::new(6), false));
            crate::t!("{a} – {b}", "{a}〜{b}")
        };
        // One menu for a week, a day, or neither, with the number each would list
        let count = |a: NaiveDate, b: NaiveDate| finished.iter().filter(|(d, _)| (a..=b).contains(d)).count();
        let option = |words: String, n: usize, value: String| {
            json!({"text": {"type": "plain_text", "text": crate::t!("{words}: {n}", "{words} {n}件")}, "value": value})
        };
        let whole = option(crate::t!("Whole month", "月全体"), count(month, last), "all".into());
        let weeks: Vec<(NaiveDate, Value)> = (sunday_of(month).iter_weeks().take_while(|w| *w <= last))
            .map(|w| (w, count(w, w + Days::new(6))))
            .filter(|(w, n)| *n > 0 || s.week == Some(*w))
            .map(|(w, n)| (w, option(week_words(w), n, format!("w{w}"))))
            .collect();
        let days: Vec<(NaiveDate, Value)> = (month.iter_days().take_while(|d| *d <= last))
            .map(|d| (d, count(d, d)))
            .filter(|(d, n)| *n > 0 || s.day == Some(*d))
            .map(|(d, n)| (d, option(date_words(d, true), n, format!("d{d}"))))
            .collect();
        let chosen = match (s.day, s.week) {
            (Some(d), _) => days.iter().find(|(x, _)| *x == d),
            (None, Some(w)) => weeks.iter().find(|(x, _)| *x == w),
            (None, None) => None,
        };
        let chosen = chosen.map_or(&whole, |(_, o)| o).clone();
        let mut option_groups = vec![json!({"label": {"type": "plain_text", "text": crate::t!("All", "全体")}, "options": [whole]})];
        for (label, options) in [(crate::t!("Week", "週"), weeks), (crate::t!("Day", "日"), days)] {
            if !options.is_empty() {
                let options: Vec<Value> = options.into_iter().map(|(_, o)| o).collect();
                option_groups.push(json!({"label": {"type": "plain_text", "text": label}, "options": options}));
            }
        }
        let mut nav = vec![icon("←", month_name(before), "month", before.to_string())];
        if month < this {
            nav.push(icon("→", month_name(after), "month", after.to_string()));
        }
        nav.push(json!({
            "type": "static_select",
            "action_id": format!("{ACTION}pick"),
            "placeholder": {"type": "plain_text", "text": crate::t!("Pick a week or a day", "週か日を選ぶ")},
            "option_groups": option_groups,
            "initial_option": chosen,
        }));
        out.push(header(month_name(month)));
        out.push(actions(nav));

        let (what, first, last) = match (s.day, s.week) {
            (Some(d), _) => (crate::t!(" {}", "{} ", date_words(d, true)), d, d),
            (None, Some(w)) => (crate::t!(" {}", "{} ", week_words(w)), w, w + Days::new(6)),
            (None, None) => (String::new(), month, last),
        };
        out.push(self.calendar(&finished, month, (s.day.is_some() || s.week.is_some()).then_some((first, last))));
        out.push(context(crate::t!("In brackets: threads done that day, not counting the ones they asked.", "( ) は、その日に完了した件数です(依頼先は数えません)。")));
        let threads: Vec<usize> = finished.iter().filter(|(d, _)| (first..=last).contains(d)).map(|(_, i)| *i).collect();
        let n = threads.len();
        out.push(header(crate::t!("✅ Done{what}: {n}", "✅ {what}完了 {n}件")));
        if threads.is_empty() {
            out.push(context(crate::t!("None", "ありません")));
            return;
        }
        out.extend(self.page(&threads, s.from, MAX_BLOCKS - out.len(), &s.open));
    }

    /// The month in letters of one width, with the number finished under each date and the chosen dates in
    /// `[ ]`. Not a table: Slack gives each column of one 120 px at least, so seven do not fit beside an
    /// open thread or on a phone.
    fn calendar(&self, finished: &[(NaiveDate, usize)], month: NaiveDate, chosen: Option<(NaiveDate, NaiveDate)>) -> Value {
        let mut text = String::new();
        for (i, d) in crate::t!("Su Mo Tu We Th Fr Sa", "日 月 火 水 木 金 土").split(' ').enumerate() {
            // A Japanese letter is a third of a letter short of two others
            let short = if d.is_ascii() || i % 3 != 2 { "" } else { " " };
            text.push_str(&format!("  {d} {short}"));
        }
        let end = month + Months::new(1);
        for w in sunday_of(month).iter_weeks().take_while(|w| *w < end) {
            let (mut dates, mut counts) = (String::new(), String::new());
            for day in w.iter_days().take(7) {
                let (l, r) = if chosen.is_some_and(|(a, b)| (a..=b).contains(&day)) { ('[', ']') } else { (' ', ' ') };
                dates.push_str(&format!(" {l}{:>2}{r}", day.day()));
                counts.push_str(&match finished.iter().filter(|(d, _)| *d == day).count() {
                    0 => " ".repeat(5),
                    n => format!("{:>5}", format!("({n})")),
                });
            }
            text.push_str(&format!("\n{}\n{}\n", dates.trim_end(), counts.trim_end()));
        }
        json!({"type": "rich_text", "elements": [{"type": "rich_text_preformatted", "elements": [words(text.trim_end().into())]}]})
    }
}

// ── opening and pressing ────────────────────────────────────────────────────

/// How a thread leaves "ready for your check".
fn check_hint() -> Value {
    context(crate::t!("Claude's work is over. Write `done` in a thread to mark it done.", "Claude の作業は終わっています。スレッドに `done` と書くと完了になります。"))
}

/// Slack refuses the whole page over two buttons of one block with the same `action_id`: a repeated one
/// gets a number, which a press leaves out again ([`pressed`]).
fn tell_apart(block: &mut Value) {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for b in block.get_mut("elements").and_then(|e| e.as_array_mut()).into_iter().flatten() {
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

fn view(mut blocks: Vec<Value>, shown: &Shown) -> Value {
    blocks.iter_mut().for_each(tell_apart);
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
        let Some(name) = action["action_id"].as_str().and_then(pressed) else {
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
