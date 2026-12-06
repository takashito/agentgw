//! Each channel's topic says what the channel is for (its purpose without the tags), then where its
//! work runs, which account it uses and how many conversations run in it, as one line:
//! ``The app's backend | machine: 🟢 `build-box` / path: `/srv/app` / Account: `default` / Active Session: 2``.
//!
//! **The gateway writes it**, since only it knows every channel's machine and account; the counts
//! come from each machine (`accounts::Fleet::read_channel_uses`). A line is written only once it has
//! stayed the same for [`SETTLE_MS`], and a change of the count alone waits [`COUNT_GAP_MS`] after
//! the channel's last write, so a busy channel does not rewrite its topic every minute. Slack posts
//! "set the channel topic" for every change; the bot deletes that line right away.
//!
//! **What the topic held before moves to the purpose** (Slack's "description"), once, before the
//! first write: the channel tags (`role=repo team=ops`) are read from either place. When the two
//! together are longer than Slack allows, the purpose keeps its own text with the tags in front, and
//! the topic's text is dropped. What both held is kept in `channel-topics.json`.
//!
//! **What a person writes in the topic stays**, word for word, in front of the line (`kept_front`):
//! the gateway only rewrites what it wrote itself. A person who rewrites the topic later keeps their
//! new text, and the line is put back after it. The topic is read again right before each write.
//!
//! Switched by `AGENTGW_CHANNEL_TOPICS` in the gateway's `.env`: unset or `off` (the default), `all`,
//! or channel ids separated by commas.

use super::accounts::ChannelUse;
use super::{Fleet, now_ms, rlog};
use std::collections::BTreeMap;
use std::sync::Arc;

const KEY: [&str; 1] = ["AGENTGW_CHANNEL_TOPICS"];
const FILE: &str = "channel-topics.json";
/// How often the lines are worked out.
const ROUND: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a new line has to stay the same before it is written.
pub const SETTLE_MS: u64 = 2 * 60_000;
/// How long after a channel's last write a change of the count alone waits.
pub const COUNT_GAP_MS: u64 = 10 * 60_000;
/// Slack's limit on a purpose, in characters.
const PURPOSE_MAX: usize = 250;
/// How every line agentgw writes starts — how a topic is known to be ours.
const MARK: &str = "machine: ";

/// Which channels get the line.
#[derive(Debug, PartialEq, Eq)]
pub enum Which {
    Off,
    All,
    Only(Vec<String>),
}

impl Which {
    pub fn of(v: Option<&str>) -> Self {
        match v.map(str::trim).unwrap_or("") {
            "" | "off" | "0" | "false" => Which::Off,
            "all" | "on" => Which::All,
            ids => Which::Only(ids.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()),
        }
    }

    pub fn wants(&self, channel: &str) -> bool {
        match self {
            Which::Off => false,
            Which::All => true,
            Which::Only(ids) => ids.iter().any(|i| i == channel),
        }
    }
}

/// The line for one channel. The dots are written as Slack stores them (`:red_circle:`), so the
/// topic read back is the same text.
pub fn line(u: &ChannelUse) -> String {
    let dot = if u.online { ":large_green_circle:" } else { ":red_circle:" };
    let path = u.folder.as_deref().filter(|p| !p.is_empty()).unwrap_or("unknown");
    let active = u.active.map(|n| n.to_string()).unwrap_or_else(|| "unknown".to_string());
    format!("{MARK}{dot} `{}` / path: `{path}` / Account: `{}` / Active Session: {active}", u.machine, u.account)
}

/// The line without its count: two lines equal here differ in the count alone.
fn without_count(line: &str) -> &str {
    line.rsplit_once(" / Active Session:").map(|(head, _)| head).unwrap_or(line)
}

/// Whether a topic is a line agentgw wrote (alone, or after the channel's description).
pub fn is_ours(topic: &str) -> bool {
    let t = topic.trim_start();
    t.starts_with(MARK) || t.contains(&format!("{SEP}{MARK}"))
}

/// Slack's limit on a topic, in characters.
const TOPIC_MAX: usize = 250;
/// Between the description and the line: the topic shows as one line.
const SEP: &str = " | ";

/// What a channel is for, as its topic starts: its purpose without the tags. When it does not fit
/// in `room` characters, its first sentence (up to `。`, or `. ` in English); when even that does
/// not fit, cut with `…`.
pub fn description(purpose: &str, room: usize) -> String {
    let text = purpose.split_whitespace().filter(|w| !is_tag(w)).collect::<Vec<_>>().join(" ");
    if text.chars().count() <= room {
        return text;
    }
    let first = match (text.find('。'), text.find(". ")) {
        (Some(a), Some(b)) if b < a => Some(&text[..b + 1]),
        (Some(a), _) => Some(&text[..a]),
        (None, Some(b)) => Some(&text[..b + 1]),
        (None, None) => None,
    };
    if let Some(first) = first.filter(|f| f.chars().count() <= room) {
        return first.to_string();
    }
    if room == 0 {
        return String::new();
    }
    format!("{}…", text.chars().take(room - 1).collect::<String>())
}

/// The whole topic: the channel's description, then the line. Only a channel whose purpose says
/// what it is for (`role=`) gets the description: test channels and the gateway's home show the
/// line alone.
pub fn topic_text(purpose: &str, line: &str) -> String {
    if !purpose.split_whitespace().any(|w| w.starts_with("role=") && is_tag(w)) {
        return line.to_string();
    }
    let room = TOPIC_MAX.saturating_sub(line.chars().count() + SEP.chars().count());
    match description(purpose, room) {
        d if d.is_empty() => line.to_string(),
        d => format!("{d}{SEP}{line}"),
    }
}

/// What sits in front of the line in a topic: everything before ` | machine: `, nothing when the
/// topic is the line alone, the whole topic when it has no line.
pub fn front(topic: &str) -> &str {
    let t = topic.trim();
    match t.find(&format!("{SEP}{MARK}")) {
        Some(i) => t[..i].trim_end(),
        None if t.starts_with(MARK) => "",
        None => t,
    }
}

/// The description the gateway itself would put in front (empty for a channel without `role=`).
fn our_front(purpose: &str, line: &str) -> String {
    front(&topic_text(purpose, line)).to_string()
}

/// Whose text is in front of the line now: `Some` = a person's, kept as it is; `None` = ours.
/// `topic` is the topic as read from Slack. **What a person wrote is never dropped**: the front is
/// theirs unless it is empty, is the description we would write, or is what we wrote ourselves
/// (the topic was read before our last write reached it, or only the count changed).
pub fn kept_front(e: &Entry, topic: &str, purpose: &str, line: &str) -> Option<String> {
    let now = front(topic);
    if topic.trim() == e.written.trim() || (!e.written.is_empty() && now == front(&e.written)) {
        return e.kept.clone();
    }
    if now.is_empty() || now == our_front(purpose, line) {
        return None;
    }
    Some(now.to_string())
}

/// The topic to write: a person's text, then the line; or the channel's description, then the line.
/// A person's text is never cut: when the two do not fit, the end of the line goes.
pub fn compose(kept: Option<&str>, purpose: &str, line: &str) -> String {
    match kept {
        None => topic_text(purpose, line),
        Some(h) => {
            let full = format!("{h}{SEP}{line}");
            if full.chars().count() <= TOPIC_MAX {
                return full;
            }
            // No room for even the start of the line: the person's text alone
            if h.chars().count() + SEP.chars().count() + MARK.chars().count() + 20 > TOPIC_MAX {
                return h.to_string();
            }
            let room = TOPIC_MAX.saturating_sub(1);
            format!("{}…", full.chars().take(room).collect::<String>())
        }
    }
}

/// A channel tag: `key=value`, the key a plain word.
fn is_tag(word: &str) -> bool {
    word.split_once('=')
        .is_some_and(|(k, v)| !k.is_empty() && !v.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// The purpose a channel's old topic moves into, `None` when there is nothing to move (an empty
/// topic, one that is already our line, or a purpose that already carries a `role=` tag: someone
/// wrote that purpose in its final form). The topic goes after the purpose's own text; when both
/// do not fit, the purpose keeps its own text with the topic's tags after it.
pub fn moved_purpose(topic: &str, purpose: &str) -> Option<String> {
    let (topic, purpose) = (topic.trim(), purpose.trim());
    if topic.is_empty() || is_ours(topic) || purpose.split_whitespace().any(|w| w.split_once('=').is_some_and(|(k, _)| k.eq_ignore_ascii_case("role"))) {
        return None;
    }
    let join = |a: &str, b: &str| match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a} {b}"),
    };
    let full = join(purpose, topic);
    if full.chars().count() <= PURPOSE_MAX {
        return Some(full);
    }
    let tags: Vec<&str> = topic
        .split_whitespace()
        .filter(|w| is_tag(w) && !purpose.split_whitespace().any(|p| p == *w))
        .collect();
    let tags = tags.join(" ");
    let short = join(purpose, &tags);
    if short.chars().count() <= PURPOSE_MAX {
        return Some(short);
    }
    // Still too long: Slack would refuse it whole, so the end of the purpose's text goes and the
    // tags stay at the end
    let room = PURPOSE_MAX.saturating_sub(tags.chars().count() + if tags.is_empty() { 1 } else { 2 });
    Some(join(&format!("{}…", purpose.chars().take(room).collect::<String>()), &tags))
}

/// What the gateway knows of one channel's topic.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    /// The line it holds now (written by us, or found there). Empty = not looked at yet.
    #[serde(default)]
    pub written: String,
    /// When it was written. 0 = found there, not written by this gateway.
    #[serde(default)]
    pub written_ms: u64,
    /// The topic and purpose before agentgw wrote any, as they were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_topic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_purpose: Option<String>,
    /// When the old topic was moved to the purpose (or found to need no move). 0 = not yet.
    #[serde(default)]
    pub moved_ms: u64,
    /// Text a person wrote in front of the line, kept as it is. `None` = the front is ours (the
    /// channel's description from its purpose, or nothing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<String>,
    /// A new line waiting to settle, and since when. Memory only.
    #[serde(skip)]
    pub pending: Option<(String, u64)>,
}

impl Entry {
    /// Whether `line` is to be written now. Keeps track of how long it has been the same.
    pub fn due(&mut self, line: &str, now: u64) -> bool {
        if self.written == line {
            self.pending = None;
            return false;
        }
        let since = match &self.pending {
            Some((waiting, since)) if waiting == line => *since,
            _ => {
                self.pending = Some((line.to_string(), now));
                return false;
            }
        };
        if now.saturating_sub(since) < SETTLE_MS {
            return false;
        }
        let count_only = without_count(&self.written) == without_count(line);
        !(count_only && now.saturating_sub(self.written_ms) < COUNT_GAP_MS)
    }
}

/// Every channel's [`Entry`], kept in `channel-topics.json`.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Book {
    #[serde(default)]
    pub channels: BTreeMap<String, Entry>,
}

impl Fleet {
    fn load_topics(&self) -> Book {
        serde_json::from_value(self.dir.read_json_or(FILE, serde_json::json!({}))).unwrap_or_default()
    }

    fn save_topics(&self, book: &Book) {
        let value = serde_json::to_value(book).unwrap_or_default();
        if let Err(e) = self.dir.write_json_atomic(FILE, &value) {
            rlog("error", &format!("topics: could not write {FILE}: {e}"));
        }
    }

    pub(crate) async fn drive_topics(self: Arc<Self>) {
        let mut book = self.load_topics();
        let mut tick = tokio::time::interval(ROUND);
        loop {
            tick.tick().await;
            self.topic_round(&mut book, now_ms()).await;
        }
    }

    /// One round: work out each wanted channel's line, and write those that are due.
    pub(crate) async fn topic_round(self: &Arc<Self>, book: &mut Book, now: u64) {
        let which = Which::of(self.setting(&KEY).as_deref());
        if which == Which::Off {
            return;
        }
        let mut changed = false;
        for u in self.read_channel_uses().await.iter().filter(|u| which.wants(&u.channel)) {
            let channel = u.channel.as_str();
            let e = book.channels.entry(channel.to_string()).or_default();
            // First sight: what is there now. Our own line from before a restart counts as written
            if e.written.is_empty() && e.before_topic.is_none() && e.moved_ms == 0 {
                let Ok((_, topic, purpose)) = self.api.channel_info(channel).await else {
                    rlog("info", &format!("topics: could not read {channel}'s topic"));
                    continue;
                };
                if is_ours(&topic) {
                    e.written = topic;
                    e.moved_ms = now;
                } else {
                    e.before_topic = Some(topic);
                    e.before_purpose = Some(purpose);
                }
                changed = true;
            }
            // The purpose the description comes from: the one it will have once the old topic has
            // moved into it, so the first write already carries it
            let moving = (e.moved_ms == 0)
                .then(|| {
                    let (topic, purpose) = (e.before_topic.clone().unwrap_or_default(), e.before_purpose.clone().unwrap_or_default());
                    moved_purpose(&topic, &purpose).filter(|to| to != purpose.trim())
                })
                .flatten();
            let purpose = moving.clone().unwrap_or_else(|| u.purpose.clone());
            let bare = line(u);
            // A person's text in front stays in front. The old topic that moves to the purpose is
            // not kept here as well: it would show twice
            let kept = if moving.is_some() { None } else { kept_front(e, &u.topic, &purpose, &bare) };
            let line = compose(kept.as_deref(), &purpose, &bare);
            if !e.due(&line, now) {
                continue;
            }
            // **Read again right before writing**: the list above can be 10 minutes old, and a
            // person may have rewritten the topic since. Their newest text is what stays in front
            let (kept, line) = if moving.is_some() {
                (kept, line)
            } else {
                match self.api.channel_info(channel).await {
                    Ok((_, fresh, _)) => {
                        let kept = kept_front(e, &fresh, &purpose, &bare);
                        let line = compose(kept.as_deref(), &purpose, &bare);
                        if fresh.trim() == line.trim() {
                            // Already says it (a person put it back, or our write was not yet seen)
                            e.written = line;
                            e.kept = kept;
                            e.pending = None;
                            self.save_topics(book);
                            continue;
                        }
                        (kept, line)
                    }
                    Err(err) => {
                        rlog("info", &format!("topics: could not read {channel}'s topic before writing: {err}"));
                        continue;
                    }
                }
            };
            if e.moved_ms == 0 {
                if let Some(to) = moving {
                    if let Err(err) = self.api.set_channel_purpose(channel, &to).await {
                        rlog("error", &format!("topics: could not move {channel}'s topic to its purpose: {err}"));
                        continue;
                    }
                    rlog("info", &format!("topics: moved {channel}'s topic to its purpose"));
                }
                e.moved_ms = now;
                changed = true;
            }
            if let Err(err) = self.api.set_channel_topic(channel, &line).await {
                rlog("error", &format!("topics: could not write {channel}'s topic: {err}"));
                continue;
            }
            if let Err(err) = self.api.delete_change_notices(channel).await {
                rlog("info", &format!("topics: could not delete the change notice in {channel}: {err}"));
            }
            rlog("info", &format!("topics: {channel} → {line}"));
            e.written = line;
            e.written_ms = now;
            e.kept = kept;
            e.pending = None;
            // **Written down at once**: a round of 20 channels takes 20 seconds, and an update's
            // restart in the middle of it had the next process write the same topics again
            self.save_topics(book);
            changed = false;
        }
        if changed {
            self.save_topics(book);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn use_of(online: bool, active: Option<u64>) -> ChannelUse {
        ChannelUse {
            channel: "C1".into(),
            machine: "build-box".into(),
            online,
            folder: Some("/srv/app".into()),
            account: "work".into(),
            account_from: None,
            purpose: String::new(),
            topic: String::new(),
            name: String::new(),
            active,
            running_on: Default::default(),
        }
    }

    #[test]
    fn the_line_follows_the_owners_example() {
        assert_eq!(
            line(&use_of(true, Some(5))),
            "machine: :large_green_circle: `build-box` / path: `/srv/app` / Account: `work` / Active Session: 5"
        );
        let away = ChannelUse { folder: None, ..use_of(false, None) };
        assert_eq!(line(&away), "machine: :red_circle: `build-box` / path: `unknown` / Account: `work` / Active Session: unknown");
        assert!(is_ours(&line(&away)));
        assert!(!is_ours("role=repo team=ops"));
    }

    #[test]
    fn switched_by_the_setting() {
        assert_eq!(Which::of(None), Which::Off);
        assert_eq!(Which::of(Some("off")), Which::Off);
        assert!(Which::of(Some("all")).wants("C9"));
        let only = Which::of(Some("C1, C2"));
        assert!(only.wants("C2") && !only.wants("C3"));
    }

    /// A line is written once it stayed the same for two minutes; a change of the count alone waits
    /// ten minutes after the last write, a change of anything else does not.
    #[test]
    fn a_line_is_written_once_it_settles() {
        let mut e = Entry::default();
        let a = line(&use_of(true, Some(1)));
        assert!(!e.due(&a, 0), "first seen");
        assert!(!e.due(&a, 60_000), "one minute");
        assert!(e.due(&a, 120_000), "settled");
        e.written = a.clone();
        e.written_ms = 120_000;
        assert!(!e.due(&a, 180_000), "the same line is not written again");
        // The count alone: settles, then waits for ten minutes after the last write
        let b = line(&use_of(true, Some(2)));
        assert!(!e.due(&b, 180_000));
        assert!(!e.due(&b, 300_000), "settled, but only {} min after the write", (300_000 - 120_000) / 60_000);
        assert!(e.due(&b, 720_000), "ten minutes after the write");
        // A count that goes back before it settles is never written
        let mut f = Entry { written: a.clone(), written_ms: 0, ..Default::default() };
        assert!(!f.due(&b, 1_000_000));
        assert!(!f.due(&a, 1_060_000));
        assert!(f.pending.is_none());
        // Anything else: as soon as it settles
        let c = line(&use_of(false, None));
        let mut g = Entry { written: a, written_ms: 1_000_000, ..Default::default() };
        assert!(!g.due(&c, 1_000_000));
        assert!(g.due(&c, 1_120_000));
    }

    #[test]
    fn the_old_topic_moves_after_the_purpose() {
        assert_eq!(moved_purpose("role=repo team=home", "").as_deref(), Some("role=repo team=home"));
        assert_eq!(moved_purpose("role=repo team=pc nucbox", "the nucbox channel").as_deref(), Some("the nucbox channel role=repo team=pc nucbox"));
        assert_eq!(moved_purpose("", "kept"), None);
        assert_eq!(moved_purpose("machine: :red_circle: `x` / path: `?`", "kept"), None);
    }

    /// Both together longer than Slack's 250 characters: the purpose's own text with the topic's
    /// tags after it; the topic's text goes (a copy is kept).
    #[test]
    fn a_topic_that_does_not_fit_keeps_only_its_tags() {
        let topic = format!("role=repo team=work {}", "あ".repeat(100));
        let purpose = "い".repeat(160);
        let got = moved_purpose(&topic, &purpose).unwrap();
        assert_eq!(got, format!("{purpose} role=repo team=work"));
        // A purpose already holding a tag does not get it twice
        let got = moved_purpose(&topic, &format!("{purpose} team=work")).unwrap();
        assert_eq!(got, format!("{purpose} team=work role=repo"));
        // Even that too long: the purpose's text is cut, the tags stay at the end
        let got = moved_purpose(&topic, &"う".repeat(249)).unwrap();
        assert_eq!(got.chars().count(), 250);
        assert!(got.starts_with('う') && got.ends_with("う… role=repo team=work"), "{got}");
    }

    /// The topic starts with what the channel is for — its purpose without the tags — then the line.
    #[test]
    fn the_topic_starts_with_the_channels_description() {
        let l = line(&use_of(true, Some(2)));
        assert_eq!(topic_text("agentgw の開発 role=repo team=ops", &l), format!("agentgw の開発 | {l}"));
        assert_eq!(topic_text("role=cos", &l), l, "no words but tags: the line alone");
        assert_eq!(topic_text("", &l), l);
        // No role tag (a test channel, the gateway's home): the line alone
        assert_eq!(topic_text("Test channel for agentgw. Harmless commands only.", &l), l);
        assert_eq!(topic_text("OPS-145 の試験用。済んだらアーカイブする", &l), l);
        assert_eq!(topic_text("about role= things", &l), l, "an empty role= is not a tag");
        assert!(is_ours(&topic_text("agentgw の開発 role=repo", &l)));
        assert!(!is_ours("machines: are fun | not ours"));
        // Too long for Slack's 250: up to the first 。, else cut
        let room = 250 - l.chars().count() - 3;
        let long = format!("{}。{} role=repo", "あ".repeat(10), "い".repeat(room));
        assert_eq!(topic_text(&long, &l), format!("{} | {l}", "あ".repeat(10)));
        let longer = format!("{} role=repo", "う".repeat(room + 5));
        let t = topic_text(&longer, &l);
        assert_eq!(t.chars().count(), 250);
        assert!(t.starts_with('う') && t.contains("う… | machine: "), "{t}");
        // English: the first sentence ends at ". "
        let english = format!("A test channel. {} role=repo", "x".repeat(room));
        assert_eq!(topic_text(&english, &l), format!("A test channel. | {l}"));
    }

    /// What is in front of the line, and whose it is.
    #[test]
    fn a_persons_text_in_front_is_kept_and_ours_is_not() {
        let l = line(&use_of(true, Some(2)));
        assert_eq!(front(&format!("A lead. role=lead | {l}")), "A lead. role=lead");
        assert_eq!(front(&l), "");
        assert_eq!(front("A lead. role=lead"), "A lead. role=lead");
        let ours = "agentgw の開発 role=repo team=ops";
        let e = Entry { written: topic_text(ours, &l), ..Default::default() };
        // Our own description in front: ours, follows the purpose
        assert_eq!(kept_front(&e, &e.written, ours, &l), None);
        // A person's text: kept, word for word
        let owner = "Owner の窓口 role=cos";
        assert_eq!(kept_front(&e, owner, "", &l).as_deref(), Some(owner));
        assert_eq!(kept_front(&e, &format!("{owner} | {l}"), "", &l).as_deref(), Some(owner));
        // Once kept, our own write of it read back stays theirs
        let e = Entry { written: compose(Some(owner), "", &l), kept: Some(owner.into()), ..Default::default() };
        assert_eq!(kept_front(&e, &e.written, "", &l).as_deref(), Some(owner));
        assert_eq!(kept_front(&e, owner, "", &l).as_deref(), Some(owner), "read before our write reached it");
        // The line alone, or nothing: ours
        assert_eq!(kept_front(&Entry::default(), &l, ours, &l), None);
        assert_eq!(kept_front(&Entry::default(), "", ours, &l), None);
        // Composed: theirs, then the line; never cut
        assert_eq!(compose(Some(owner), "", &l), format!("{owner} | {l}"));
        let long = "あ".repeat(200);
        let t = compose(Some(&long), "", &l);
        assert!(t.starts_with(&long) && t.chars().count() == 250 && is_ours(&t), "{t}");
        let longer = "い".repeat(240);
        assert_eq!(compose(Some(&longer), "", &l), longer, "no room: their text alone");
    }

    /// A purpose that already says what the channel is (`role=`) was written in its final form:
    /// the topic is only overwritten with the line, not moved.
    #[test]
    fn a_purpose_with_a_role_tag_is_left_as_it_is() {
        assert_eq!(moved_purpose("role=lead team=home linear=HOME", "The home team's lead. role=lead team=home"), None);
        assert_eq!(moved_purpose("old words", "The app. ROLE=repo team=work"), None);
        // team= alone does not count
        assert_eq!(moved_purpose("old words", "The app. team=work").as_deref(), Some("The app. team=work old words"));
    }

    /// The tags are read wherever they sit in the purpose, and without `linear=`.
    #[test]
    fn tags_after_the_text_and_without_linear_are_read() {
        use super::super::accounts::ChannelRow;
        let row = ChannelRow { id: "C".into(), name: "n".into(), topic: "machine: x".into(), purpose: "家のチームの Lead。 role=lead team=home".into() };
        assert_eq!((row.tag("role").as_deref(), row.tag("team").as_deref(), row.tag("linear")), (Some("lead"), Some("home"), None));
        assert!(super::super::plan_reports::is_repo("アプリの開発 role=repo team=home"));
    }
}
