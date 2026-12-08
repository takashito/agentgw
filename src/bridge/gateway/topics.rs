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
//! **The topic is the channel's description and tags, then the line**:
//! `The app's backend role=repo team=ops | machine: …` — the form the Owner gave the Leads' channels
//! by hand, with nothing left in the purpose (Slack's "description"). A channel whose description
//! and tags are still in its purpose (the form before) has them moved in front of the line, tags
//! last, and its purpose emptied (`plan`). The tags are read from either place, so nothing is lost
//! while the two are on their way. When the whole does not fit in Slack's 250 characters, the
//! description is shortened; the tags and the line stay (`compose`).
//!
//! **What a person writes in the topic stays** in front of the line (`kept_front`): the gateway only
//! rewrites what it wrote itself. A person who rewrites the topic later keeps their new text, and the
//! line is put back after it. The topic is read again right before each write. What the topic and
//! purpose held before agentgw first wrote, and each purpose it emptied, are kept in
//! `channel-topics.json`.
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
        // A DM has no topic to write
        if crate::chat::slack::SlackId::is_dm(channel) {
            return false;
        }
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
    // Ours: the purpose's description, whole or cut short at any length (the room for it changed with
    // the line)
    let cut = now.trim_end_matches('…');
    let (text, _) = split_tags(purpose);
    if now.is_empty() || now == our_front(purpose, line) || (has_role(purpose) && !cut.is_empty() && text.starts_with(cut)) {
        return None;
    }
    Some(now.to_string())
}

/// What goes in front of the line, and whether the purpose is to be emptied. A person's text (or
/// the text moved from the purpose before) stays. Else a purpose that says what the channel is for
/// (`role=`) moves in front, tags last, and is emptied. Else nothing: the line alone (test channels,
/// the gateway's home).
pub fn plan(e: &Entry, topic: &str, purpose: &str, line: &str) -> (Option<String>, bool) {
    if let Some(kept) = kept_front(e, topic, purpose, line) {
        return (Some(kept), false);
    }
    if has_role(purpose) {
        let (text, tags) = split_tags(purpose);
        return (Some(join(&text, &tags)), true);
    }
    (None, false)
}

/// The topic to write: the text in front, then the line. When the two do not fit, the description
/// in the text is shortened (its first sentence, else cut with `…`); its tags and the line stay.
pub fn compose(kept: Option<&str>, line: &str) -> String {
    let Some(h) = kept.map(str::trim).filter(|h| !h.is_empty()) else {
        return line.to_string();
    };
    let full = format!("{h}{SEP}{line}");
    if full.chars().count() <= TOPIC_MAX {
        return full;
    }
    let (text, tags) = split_tags(h);
    let tail = format!("{SEP}{line}");
    let room = TOPIC_MAX.saturating_sub(tail.chars().count() + tags.chars().count() + if tags.is_empty() { 0 } else { 1 });
    format!("{}{tail}", join(&description(&text, room), &tags))
}

/// Two parts with a space between, either of them possibly empty.
fn join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a} {b}"),
    }
}

/// The words of a text and its tags, apart, each in their order.
fn split_tags(s: &str) -> (String, String) {
    let (tags, words): (Vec<&str>, Vec<&str>) = s.split_whitespace().partition(|w| is_tag(w));
    (words.join(" "), tags.join(" "))
}

/// Whether a text says what the channel is for: a `role=` tag.
fn has_role(s: &str) -> bool {
    s.split_whitespace().any(|w| is_tag(w) && w.split_once('=').is_some_and(|(k, _)| k.eq_ignore_ascii_case("role")))
}

/// A channel tag: `key=value`, the key a plain word.
fn is_tag(word: &str) -> bool {
    word.split_once('=')
        .is_some_and(|(k, v)| !k.is_empty() && !v.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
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
    /// When the channel was first looked at. 0 = not yet. (Named for what it once marked: the old
    /// topic moved to the purpose.)
    #[serde(default)]
    pub moved_ms: u64,
    /// The text in front of the line, kept as it is: a person's, or the description and tags moved
    /// from the purpose. `None` = nothing in front.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<String>,
    /// The purpose as it was before the gateway emptied it (its text moved in front of the line).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emptied_purpose: Option<String>,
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
        // An archived or deleted channel's topic can't be written
        for u in self.read_channel_uses().await.iter().filter(|u| !u.archived && !u.gone && which.wants(&u.channel)) {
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
                } else {
                    e.before_topic = Some(topic);
                    e.before_purpose = Some(purpose);
                }
                e.moved_ms = now;
                changed = true;
            }
            let bare = line(u);
            let (kept, _) = plan(e, &u.topic, &u.purpose, &bare);
            let text = compose(kept.as_deref(), &bare);
            if !e.due(&text, now) {
                continue;
            }
            // **Read again right before writing**: the list above can be 10 minutes old, and a
            // person may have rewritten the topic (or the purpose) since. Their newest text is what
            // stays in front
            let (fresh, purpose) = match self.api.channel_info(channel).await {
                Ok((_, topic, purpose)) => (topic, purpose),
                Err(err) => {
                    rlog("info", &format!("topics: could not read {channel}'s topic before writing: {err}"));
                    continue;
                }
            };
            let (kept, empty_purpose) = plan(e, &fresh, &purpose, &bare);
            let text = compose(kept.as_deref(), &bare);
            if fresh.trim() == text.trim() && !empty_purpose {
                // Already says it (a person put it back, or our write was not yet seen)
                e.written = text;
                e.kept = kept;
                e.pending = None;
                self.save_topics(book);
                continue;
            }
            if fresh.trim() != text.trim() {
                if let Err(err) = self.api.set_channel_topic(channel, &text).await {
                    rlog("error", &format!("topics: could not write {channel}'s topic: {err}"));
                    continue;
                }
                if let Err(err) = self.api.delete_change_notices(channel).await {
                    rlog("info", &format!("topics: could not delete the change notice in {channel}: {err}"));
                }
                rlog("info", &format!("topics: {channel} → {text}"));
            }
            e.written = text;
            e.written_ms = now;
            e.kept = kept;
            e.pending = None;
            // **Written down at once**: a round of 20 channels takes 20 seconds, and an update's
            // restart in the middle of it had the next process write the same topics again. The
            // purpose is written down before it is emptied
            if empty_purpose {
                e.emptied_purpose = Some(purpose);
            }
            self.save_topics(book);
            changed = false;
            // Only once its text is in front of the line, so it is never in neither place
            if empty_purpose {
                match self.api.set_channel_purpose(channel, "").await {
                    Ok(()) => rlog("info", &format!("topics: emptied {channel}'s purpose (moved in front of the line)")),
                    Err(err) => rlog("error", &format!("topics: could not empty {channel}'s purpose: {err}")),
                }
            }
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
            archived: false,
            gone: false,
            hidden: false,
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

    /// A channel whose description and tags sit in its purpose (the form before) gets them in front
    /// of the line, tags last, and its purpose emptied; one without `role=` gets the line alone.
    #[test]
    fn the_purpose_moves_in_front_of_the_line() {
        let l = line(&use_of(true, Some(2)));
        let purpose = "agentgw の開発 role=repo team=ops";
        // As the gateway left it: our description in front, the tags in the purpose
        let e = Entry { written: topic_text(purpose, &l), ..Default::default() };
        let (kept, empty) = plan(&e, &e.written, purpose, &l);
        assert_eq!((kept.as_deref(), empty), (Some(purpose), true));
        assert_eq!(compose(kept.as_deref(), &l), format!("{purpose} | {l}"));
        // Tags first in the purpose: the text first in the topic
        let (kept, _) = plan(&Entry::default(), "", "role=repo team=pc the winpc channel", &l);
        assert_eq!(kept.as_deref(), Some("the winpc channel role=repo team=pc"));
        // Our description cut short at another length (the line was longer then): still ours
        let cut = format!("{}… | {l}", "agentgw の");
        assert_eq!(plan(&Entry::default(), &cut, purpose, &l), (Some(purpose.into()), true));
        // Moved: from then on, it is the text in front, and the purpose is not touched again
        let e = Entry { written: compose(Some(purpose), &l), kept: Some(purpose.into()), ..Default::default() };
        assert_eq!(plan(&e, &e.written, "", &l), (Some(purpose.into()), false));
        assert_eq!(plan(&e, &e.written, purpose, &l), (Some(purpose.into()), false), "the purpose read before it was emptied");
        // A person's text in front stays, and a purpose with tags is left alone (nothing is lost)
        let owner = "Owner の窓口";
        assert_eq!(plan(&Entry::default(), owner, purpose, &l), (Some(owner.into()), false));
        // No role tag (a test channel, the gateway's home): the line alone, the purpose untouched
        assert_eq!(plan(&Entry::default(), "", "Test channel for agentgw. team=ops", &l), (None, false));
        assert_eq!(compose(None, &l), l);
    }

    /// Longer than Slack's 250 characters: the description is shortened, the tags and the line stay.
    #[test]
    fn too_long_shortens_the_description_only() {
        let l = line(&use_of(true, Some(2)));
        let tail = format!(" role=repo team=work | {l}");
        let room = 250 - tail.chars().count();
        // Up to the first 。 when that fits
        let front = format!("{}。{} role=repo team=work", "あ".repeat(10), "い".repeat(room));
        assert_eq!(compose(Some(&front), &l), format!("{}{tail}", "あ".repeat(10)));
        // Else cut with …
        let front = format!("{} role=repo team=work", "う".repeat(room + 5));
        let t = compose(Some(&front), &l);
        assert_eq!(t.chars().count(), 250);
        assert!(t.starts_with('う') && t.ends_with(&format!("う…{tail}")), "{t}");
        // Tags first in a person's text: still kept, after the shortened description
        let front = format!("role=lead team=work {}", "え".repeat(room + 5));
        assert!(compose(Some(&front), &l).ends_with(&format!("え…{}", tail.replace("role=repo", "role=lead"))));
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
        assert_eq!(topic_text("権限の試験用。済んだらアーカイブする", &l), l);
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
        let e = Entry { written: compose(Some(owner), &l), kept: Some(owner.into()), ..Default::default() };
        assert_eq!(kept_front(&e, &e.written, "", &l).as_deref(), Some(owner));
        assert_eq!(kept_front(&e, owner, "", &l).as_deref(), Some(owner), "read before our write reached it");
        // The line alone, or nothing: ours
        assert_eq!(kept_front(&Entry::default(), &l, ours, &l), None);
        assert_eq!(kept_front(&Entry::default(), "", ours, &l), None);
        // Composed: theirs, then the line, word for word when it fits
        assert_eq!(compose(Some(owner), &l), format!("{owner} | {l}"));
        // Too long: shortened in what is written, but what is kept stays whole
        let long = format!("{} role=lead", "あ".repeat(200));
        let t = compose(Some(&long), &l);
        assert!(t.chars().count() == 250 && t.ends_with(&format!("あ… role=lead | {l}")), "{t}");
        let e = Entry { written: t.clone(), kept: Some(long.clone()), ..Default::default() };
        assert_eq!(kept_front(&e, &t, "", &l), Some(long));
    }

    /// The tags are read wherever they sit in the purpose, and without `linear=`.
    #[test]
    fn tags_after_the_text_and_without_linear_are_read() {
        use super::super::accounts::ChannelRow;
        let row = ChannelRow { id: "C".into(), name: "n".into(), topic: "machine: x".into(), purpose: "家のチームの Lead。 role=lead team=home".into() };
        assert_eq!((row.tag("role").as_deref(), row.tag("team").as_deref(), row.tag("linear")), (Some("lead"), Some("home"), None));
        assert!(super::super::plan_reports::is_repo("アプリの開発 role=repo team=home"));
        // In front of the line, as the topic now holds them
        let topic = compose(Some("アプリの開発 role=repo team=home"), &line(&use_of(true, Some(1))));
        let row = ChannelRow { id: "C".into(), name: "n".into(), topic: topic.clone(), purpose: String::new() };
        assert_eq!((row.tag("role").as_deref(), row.tag("team").as_deref()), (Some("repo"), Some("home")));
        assert!(super::super::plan_reports::is_repo(&topic));
    }
}
