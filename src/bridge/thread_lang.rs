//! Each Slack thread's language: what agentgw posts into a thread is written in it.
//!
//! **A thread's language is the language of the last post a person wrote in it.** A post with any
//! Japanese letter (hiragana, katakana, kanji) makes it Japanese; one with none and at least three
//! English words makes it English; anything shorter ("ok", an emoji, a bare link) leaves it as it was.
//! A long post in a language other than the one its writer uses (a report they pasted) leaves it too.
//! Code, links and mentions are not counted. A thread started by a request from another channel's agent
//! (no person in it) goes by the request's text, the same way.
//!
//! A thread with nothing on record (it predates this, or nobody wrote in it yet) is read from Slack
//! **once**, the first time something is posted there: the last post a person wrote, or failing that
//! the last request posted into it. Still nothing: the thread that asked it, if known; then the
//! language people last wrote in anywhere ([`usual`]), so a bare command (`account`) is answered in
//! the Owner's language; English when nobody wrote yet.
//!
//! When people switch language, what is posted next follows; nothing already posted is rewritten,
//! except posts rewritten in place (the ask board, progress copies, progress messages), which take the
//! new language at their next rewrite.
//!
//! Kept in `thread-langs.json` in the state directory, one book per process (the gateway and its own
//! Bridge share it), so a restart keeps every thread's language. The gateway and each machine decide
//! from the same posts by the same rule; nothing about it crosses the link.

use crate::chat::{Chat, FetchedMsg};
use crate::i18n::Lang;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
#[cfg(not(test))]
use std::sync::OnceLock;

const FILE: &str = "thread-langs.json";
/// The most threads remembered; the oldest-noted are dropped past it.
const MAX: usize = 5_000;
/// A language read from Slack (for a thread whose posts this process does not see, such as the thread
/// that asked one of ours, where its copy is drawn) is read again after this long, so a switch there is
/// followed by the next rewrite of the copy or so. One read of that thread a minute at most.
const READ_AGAIN_MS: u64 = 60_000;
/// The longest a read of a thread may take before the thread is posted to in what is on record.
const READ_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
struct Row {
    #[serde(with = "lang_code")]
    lang: Lang,
    /// When noted (ms).
    at: u64,
    /// Read from Slack rather than seen in a post coming in: read again after [`READ_AGAIN_MS`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    read: bool,
}

mod lang_code {
    use crate::i18n::Lang;
    pub fn serialize<S: serde::Serializer>(l: &Lang, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(super::code(*l))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Lang, D::Error> {
        let v: String = serde::Deserialize::deserialize(d)?;
        Ok(Lang::parse(Some(&v)))
    }
}

#[derive(Default)]
struct Book {
    path: Option<PathBuf>,
    /// `channel:thread_ts` → its language.
    rows: HashMap<String, Row>,
    /// Where to read a thread with nothing on record, and our own Slack user (whose posts are not a person's).
    api: Option<(Arc<dyn Chat>, Option<String>)>,
    /// Threads being read now (so a second caller does not read the same one again).
    reading: std::collections::HashSet<String>,
}

#[cfg(not(test))]
static BOOK: OnceLock<Mutex<Book>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    /// Tests run in parallel in one process and reuse the same channel ids: each test thread keeps its own.
    static TEST_BOOK: &'static Mutex<Book> = Box::leak(Box::default());
}

fn book() -> std::sync::MutexGuard<'static, Book> {
    #[cfg(test)]
    let m: &'static Mutex<Book> = TEST_BOOK.with(|b| *b);
    #[cfg(not(test))]
    let m: &'static Mutex<Book> = BOOK.get_or_init(Default::default);
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn key(channel: &str, thread_ts: &str) -> String {
    format!("{channel}:{thread_ts}")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn code(l: Lang) -> &'static str {
    match l {
        Lang::Ja => "ja",
        Lang::En => "en",
    }
}

/// Load the book from `dir` and say where to read threads with nothing on record. Called once at start
/// by the gateway and by the Bridge; a second call only fills what is missing.
pub fn open(dir: Option<PathBuf>, api: Arc<dyn Chat>, bot_user_id: Option<String>) {
    let mut b = book();
    if b.path.is_none() {
        if let Some(dir) = dir {
            let path = dir.join(FILE);
            if let Ok(raw) = std::fs::read_to_string(&path) {
                let saved: HashMap<String, Row> = serde_json::from_str(&raw).unwrap_or_default();
                for (k, row) in saved {
                    b.rows.entry(k).or_insert(row);
                }
            }
            b.path = Some(path);
        }
    }
    if b.api.is_none() || bot_user_id.is_some() {
        b.api = Some((api, bot_user_id));
    }
}

fn save(b: &Book) {
    let Some(path) = &b.path else { return };
    if let Ok(text) = serde_json::to_string(&b.rows) {
        let _ = crate::state_dir::write_atomic_at(path, &text);
    }
}

/// The language people last wrote in, in any thread: the fallback for a thread where nothing says
/// (a bare command like `account` has no words to go by). When nobody wrote anything yet, the language
/// agentgw was installed in: the very first words, asked for the setup code, answer none of the person's.
pub fn usual() -> Lang {
    persons(None).unwrap_or_else(crate::i18n::chosen)
}

/// The language `user` last wrote in, in any thread: what is shown to them alone (their Home, a direct
/// message to them) is in it. [`usual`] when they wrote nothing yet.
pub fn person(user: &str) -> Lang {
    persons(Some(user)).unwrap_or_else(crate::i18n::chosen)
}

/// What the book says, without reading Slack.
pub fn recorded(channel: &str, thread_ts: &str) -> Option<Lang> {
    book().rows.get(&key(channel, thread_ts)).map(|r| r.lang)
}

/// Whether the thread must be read from Slack before it is posted to: nothing on record, or a read
/// that is old.
fn wants_read(channel: &str, thread_ts: &str) -> bool {
    match book().rows.get(&key(channel, thread_ts)) {
        None => true,
        Some(r) => r.read && now_ms().saturating_sub(r.at) >= READ_AGAIN_MS,
    }
}

/// The thread's language for synchronous code, which cannot wait on Slack: what is on record (English
/// for nothing), with a read started in the background when [`of`] would read.
pub fn current(channel: &str, thread_ts: &str) -> Lang {
    if !channel.is_empty() && !thread_ts.is_empty() && wants_read(channel, thread_ts) {
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let (c, t) = (channel.to_string(), thread_ts.to_string());
            rt.spawn(async move {
                of(&c, &t, None).await;
            });
        }
    }
    recorded(channel, thread_ts).unwrap_or_else(usual)
}

/// Record `lang` for the thread (saved when it changed).
pub fn set(channel: &str, thread_ts: &str, lang: Lang) {
    put(channel, thread_ts, lang, false);
}

fn put(channel: &str, thread_ts: &str, lang: Lang, read: bool) {
    if channel.is_empty() || thread_ts.is_empty() {
        return;
    }
    let mut b = book();
    let k = key(channel, thread_ts);
    let before = b.rows.get(&k).copied();
    // A read does not take the place of a post seen coming in: that one is as fresh as it gets
    if read && before.is_some_and(|r| !r.read) {
        return;
    }
    b.rows.insert(k, Row { lang, at: now_ms(), read });
    if before.is_some_and(|r| r.lang == lang && r.read == read) && !read {
        return;
    }
    if b.rows.len() > MAX {
        // A person is kept however long ago they wrote: threads are what there are many of
        let mut ages: Vec<(String, u64)> = b.rows.iter().filter(|(k, _)| !is_person(k)).map(|(k, r)| (k.clone(), r.at)).collect();
        ages.sort_by_key(|(_, at)| *at);
        for (k, _) in ages.into_iter().take(b.rows.len() - MAX) {
            b.rows.remove(&k);
        }
    }
    save(&b);
}

/// A request from another channel's agent was posted in the thread. Changes the thread's language when
/// the request says which.
pub fn note(channel: &str, thread_ts: &str, text: &str) {
    if let Some(l) = detect(text) {
        set(channel, thread_ts, l);
    }
}

/// A person (`user`, when known) wrote in the thread. Changes the thread's language, and the person's
/// own, when the post says which and [`own_words`] takes it as theirs.
pub fn note_person(channel: &str, thread_ts: &str, user: Option<&str>, text: &str) {
    let Some(l) = detect(text) else { return };
    if !own_words(user, text, l) {
        return;
    }
    set(channel, thread_ts, l);
    if let Some(u) = user.filter(|u| !u.is_empty()) {
        put(USER, u, l, false);
    }
}

/// Key prefix of a person's own language in the book (`user:<id>`), kept beside the threads'.
const USER: &str = "user";
/// A post longer than this, or with more lines, is not taken as a switch of language by itself.
const OWN_CHARS: usize = 280;
const OWN_LINES: usize = 3;

/// The language `user` writes in: their last post taken as their own words, else the language people
/// last wrote in anywhere. **Not the newest thread's**: a request between agents says what its thread is
/// in, but no person wrote it. Only where no person is on record (a machine whose threads are all
/// requests) is that all there is to go by. `None` when nobody wrote anything yet.
fn persons(user: Option<&str>) -> Option<Lang> {
    let b = book();
    if let Some(r) = user.filter(|u| !u.is_empty()).and_then(|u| b.rows.get(&key(USER, u))) {
        return Some(r.lang);
    }
    let newest = |people: bool| b.rows.iter().filter(|(k, r)| !r.read && is_person(k) == people).max_by_key(|(_, r)| r.at).map(|(_, r)| r.lang);
    newest(true).or_else(|| newest(false))
}

fn is_person(key: &str) -> bool {
    key.strip_prefix(USER).is_some_and(|rest| rest.starts_with(':'))
}

/// Whether a person's post in `lang` speaks for the language they write in. **A long post in a language
/// other than theirs is something they pasted**, not their own words: on 2026-12-07 the Owner pasted
/// another Claude's English report (30 lines) into a Japanese thread, the thread turned English, and the
/// agent wrote English until the Owner said 日本語で. A short post always counts, so a person who
/// switches language is followed from their next short line.
fn own_words(user: Option<&str>, text: &str, lang: Lang) -> bool {
    let plain = strip(text);
    let short = plain.chars().count() <= OWN_CHARS && text.trim().lines().count() <= OWN_LINES;
    short || persons(user).is_none_or(|usual| usual == lang)
}

/// The thread's language, reading Slack once when nothing is on record. `parent` = the thread that
/// asked this one, if known, for a thread where nothing says.
pub async fn of(channel: &str, thread_ts: &str, parent: Option<(&str, &str)>) -> Lang {
    let had = recorded(channel, thread_ts);
    if channel.is_empty() || thread_ts.is_empty() || !wants_read(channel, thread_ts) {
        return had.unwrap_or_else(usual);
    }
    let k = key(channel, thread_ts);
    // **The guard is dropped before any fallback.** `usual()` takes the same lock, and std's Mutex
    // does not re-enter: returning `had.unwrap_or_else(usual)` from inside this block hung the
    // thread for good the first time two reads of a new thread met, and with it the whole process
    let api = {
        let mut b = book();
        if b.reading.insert(k.clone()) { Some(b.api.clone()) } else { None }
    };
    // Someone is reading it already: go with what is on record meanwhile
    let Some(api) = api else { return had.unwrap_or_else(usual) };
    let mut found = None;
    let mut answered = false;
    if let Some((api, bot)) = api {
        if let Ok(Ok(posts)) = tokio::time::timeout(READ_BUDGET, api.thread_posts(channel, thread_ts)).await {
            answered = true;
            found = from_posts(&posts, bot.as_deref());
        }
    }
    book().reading.remove(&k);
    let lang = match (found, had, parent) {
        (Some(l), _, _) => l,
        // Read, nothing says: what is on record came from an earlier read (a post seen coming in is
        // never read again), which had no more to go on than this one, so it does not stand; the
        // thread that asked, else the language people usually write in
        (None, _, Some((pc, pt))) if (pc, pt) != (channel, thread_ts) => Box::pin(of(pc, pt, None)).await,
        _ => usual(),
    };
    if answered || had.is_none() {
        put(channel, thread_ts, lang, true);
    }
    lang
}

/// Run `f` speaking the thread's language ([`of`]).
pub async fn scoped<F: std::future::Future>(channel: &str, thread_ts: &str, f: F) -> F::Output {
    let l = of(channel, thread_ts, None).await;
    crate::i18n::scoped(l, f).await
}

/// A message came in: note what it says of its thread's language (a person's post, or a request from
/// another channel's agent; not edits, deletions or reactions), then run `f` in its thread's language. A
/// request whose text says nothing takes the language of the thread that asked.
pub async fn scoped_inbound<F: std::future::Future>(msg: &crate::chat::InboundMsg, f: F) -> F::Output {
    let thread = msg.thread_ts.as_deref().unwrap_or(&msg.ts);
    let said = msg.reaction.is_none() && msg.deleted_ts.is_none() && msg.edited.is_none();
    // Of what agents send, only a request says what the thread is in: answers, notices and step
    // reports are agentgw's or another agent's words for this agent (the notices in English), and the
    // thread's people do not write them
    use crate::chat::DeliveryKind;
    let request = |o: &crate::chat::AgentOrigin| matches!(o.kind, DeliveryKind::Ask | DeliveryKind::Task);
    if said && !msg.is_unreadable() {
        match &msg.from_agent {
            Some(o) if request(o) => note(&msg.channel, thread, &msg.text),
            None if !msg.is_bot => note_person(&msg.channel, thread, msg.user.as_deref(), &msg.text),
            _ => {}
        }
    }
    let parent = msg.from_agent.as_ref().and_then(|o| Some((o.channel.as_deref()?, o.thread_ts.as_deref()?)));
    let l = of(&msg.channel, thread, parent).await;
    crate::i18n::scoped(l, f).await
}

/// Run `f` in what is on record for the thread (English for nothing), without reading Slack: for
/// events that are not a person's post, such as our own posts coming back, which say nothing new.
pub async fn scoped_known<F: std::future::Future>(channel: &str, thread_ts: &str, f: F) -> F::Output {
    crate::i18n::scoped(recorded(channel, thread_ts).unwrap_or_else(usual), f).await
}

/// [`scoped`] for a thread key (`channel:thread_ts`); `None` runs `f` as is.
pub async fn scoped_key<F: std::future::Future>(key: Option<&crate::chat::ThreadKey>, f: F) -> F::Output {
    match key.map(|k| k.split()) {
        Some((ch, Some(ts))) => scoped(&ch, &ts, f).await,
        _ => f.await,
    }
}

/// [`current`] for a thread key (English for a key without a thread).
pub fn current_key(key: &crate::chat::ThreadKey) -> Lang {
    match key.split() {
        (ch, Some(ts)) => current(&ch, &ts),
        _ => Lang::En,
    }
}

/// The language of a thread from its posts: the last one a person wrote that says which, else the last
/// request posted into it.
pub fn from_posts(posts: &[FetchedMsg], bot_user_id: Option<&str>) -> Option<Lang> {
    let mut rows: Vec<&FetchedMsg> = posts.iter().collect();
    rows.sort_by(|a, b| a.ts.cmp(&b.ts));
    let ours = |m: &FetchedMsg| m.user == "bot" || bot_user_id.is_some_and(|b| m.user == b);
    let persons_post = |m: &&&FetchedMsg| {
        detect(&m.text).filter(|l| own_words(Some(m.user.as_str()), &m.text, *l))
    };
    rows.iter().rev().filter(|m| !ours(m)).find_map(|m| persons_post(&m)).or_else(|| {
        rows.iter()
            .rev()
            .filter(|m| ours(m) && m.text.trim_start().starts_with(crate::bridge::asks::REQUEST_MARK))
            .find_map(|m| detect(&m.text))
    })
}

/// Which language `text` is written in: Japanese for any Japanese letter, English for three English words
/// or more, `None` for neither. Code, links, mentions and emoji codes are not read.
pub fn detect(text: &str) -> Option<Lang> {
    let (japanese, words) = counts(text);
    if japanese > 0 {
        return Some(Lang::Ja);
    }
    (words >= 3).then_some(Lang::En)
}

/// The **main** language of a text an agent wrote, for leaving out of a post what is not in its thread's
/// language. Unlike [`detect`] (a person's post: any Japanese letter makes it Japanese), a Japanese
/// sentence with English terms in it is Japanese, and an English sentence with one Japanese name in it
/// is English: Japanese when its Japanese letters are at least as many as its English words (a Japanese
/// word takes two or three letters), English when there are fewer and at least three English words,
/// `None` when it cannot be told (a command, a tool name, a short line). Code, links, mentions and
/// emoji codes are not counted.
pub fn main_language(text: &str) -> Option<Lang> {
    let (japanese, words) = counts(text);
    match (japanese, words) {
        (0, w) => (w >= 3).then_some(Lang::En),
        (j, w) if j >= w => Some(Lang::Ja),
        (_, w) if w >= 3 => Some(Lang::En),
        _ => Some(Lang::Ja),
    }
}

/// Japanese letters and English words (two letters or more) in `text`, code and links aside.
fn counts(text: &str) -> (usize, usize) {
    let plain = strip(text);
    let japanese = plain
        .chars()
        .filter(|c| {
            matches!(*c as u32,
                0x3040..=0x30FF   // hiragana, katakana
                | 0x31F0..=0x31FF // katakana extensions
                | 0x4E00..=0x9FFF // kanji
                | 0x3400..=0x4DBF
                | 0xFF66..=0xFF9F // half-width katakana
            ) && *c != '・' && *c != 'ー'
        })
        .count();
    // **A word is letters only**: a run with digits in it (a sign-in code, an id, a hash) is not
    // English. Split at digits, `oybxvZi0R9JT7…` read as a dozen English words, and a pasted
    // sign-in code turned a Japanese thread English (2026-12-04)
    let words = plain
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '\'' && c != '-')
        .filter(|w| w.chars().all(|c| c.is_ascii_alphabetic() || c == '\'' || c == '-'))
        .filter(|w| w.chars().filter(|c| c.is_ascii_alphabetic()).count() >= 2)
        .count();
    (japanese, words)
}

/// `text` without code (fenced and inline), `<…>` links and mentions, bare URLs and `:emoji:` codes.
fn strip(text: &str) -> String {
    let mut out = String::new();
    for (i, part) in text.split("```").enumerate() {
        if i % 2 == 0 {
            out.push_str(part);
            out.push(' ');
        }
    }
    let mut kept = String::new();
    for (i, part) in out.split('`').enumerate() {
        if i % 2 == 0 {
            kept.push_str(part);
            kept.push(' ');
        }
    }
    let mut res = String::new();
    let mut depth = 0;
    for c in kept.chars() {
        match c {
            '<' => depth += 1,
            '>' if depth > 0 => depth -= 1,
            _ if depth == 0 => res.push(c),
            _ => {}
        }
    }
    res.split_whitespace()
        .filter(|w| !w.contains("://") && !(w.len() > 2 && w.starts_with(':') && w.ends_with(':')))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(ts: &str, user: &str, text: &str) -> FetchedMsg {
        FetchedMsg { ts: ts.into(), user: user.into(), text: text.into(), thread_ts: Some("1.0".into()) }
    }

    #[test]
    fn japanese_letters_make_it_japanese_and_three_english_words_english() {
        assert_eq!(detect("進捗の言語はスレッドに合わせて"), Some(Lang::Ja));
        assert_eq!(detect("デプロイして"), Some(Lang::Ja));
        assert_eq!(detect("please deploy it now"), Some(Lang::En));
        assert_eq!(detect("fix `cargo test` and https://x.example/a 確認"), Some(Lang::Ja));
    }

    /// 2026-12-04: the Owner pasted a sign-in code in a Japanese thread, and it read as English.
    #[test]
    fn a_pasted_code_says_nothing_of_the_language() {
        assert_eq!(detect("oybxvZi0R9JT7TVYOJvOZd4OnVf5FyFkTIU6wFaSsw6cZ3T4#Wu9_c7NLcoSTcfeGAf6I5Z9ImusLRjdREPKgQTpGs9I"), None);
        assert_eq!(detect("a1b2c3 d4e5f6 g7h8i9 abc123"), None);
        assert_eq!(detect("don't re-run it"), Some(Lang::En));
        assert_eq!(detect("keep going"), None, "two words are too few");
    }

    /// A person's post with both languages makes the thread Japanese (any Japanese letter), but an
    /// agent's sentence goes by its main language.
    #[test]
    fn a_mixed_sentence_goes_by_its_main_language_and_a_mixed_post_by_any_japanese() {
        // 2: a person's post
        assert_eq!(detect("please check the 日本語 button again"), Some(Lang::Ja));
        // 4: an agent's sentence
        assert_eq!(main_language("PR を merge して CI の test を rerun する"), Some(Lang::Ja), "Japanese with English terms");
        assert_eq!(main_language("WORK-366 の検収は、nucbox の usage limit で止まっています"), Some(Lang::Ja));
        assert_eq!(
            main_language("the only Japanese left is email subjects and the \"日本語\" button"),
            Some(Lang::En),
            "English with one Japanese name"
        );
        assert_eq!(main_language("Now I will look at the results"), Some(Lang::En));
        assert_eq!(main_language("`cargo test --release`"), None, "a command says nothing");
        assert_eq!(main_language("ok done"), None, "two words say nothing");
        assert_eq!(main_language("結果を見ます"), Some(Lang::Ja));
    }

    #[test]
    fn short_posts_code_links_and_mentions_say_nothing() {
        assert_eq!(detect("ok"), None);
        assert_eq!(detect("👍 :tada:"), None);
        assert_eq!(detect("<https://example.com/some/long/path|a link here> <@U123>"), None);
        assert_eq!(detect("```\nlet this = is code only;\n```"), None);
        assert_eq!(detect("`cargo test --release here`"), None);
        assert_eq!(detect("https://linear.app/x/issue/OPS-1/fix-the-thing"), None);
    }

    #[test]
    fn the_last_post_a_person_wrote_decides_and_ours_are_skipped() {
        let posts = vec![
            post("1.1", "U_OWNER", "これを直して"),
            post("1.2", "U_BOT", "Working on it, will report back soon"),
            post("1.3", "U_OWNER", "ok"),
        ];
        assert_eq!(from_posts(&posts, Some("U_BOT")), Some(Lang::Ja), "ok says nothing; the bot's post is not a person's");
        let switched = [posts.clone(), vec![post("1.4", "U_OWNER", "let's continue in English please")]].concat();
        assert_eq!(from_posts(&switched, Some("U_BOT")), Some(Lang::En));
    }

    #[test]
    fn a_thread_with_only_a_request_goes_by_the_request_body() {
        let request = ":robot_face: request from <#C1> ([link](https://x))\n\
                       :bust_in_silhouette: Owner's post, checked by agentgw: https://x\n\n\
                       [OPS-78](https://linear.app/x) Slack の投稿を日本語に";
        assert_eq!(from_posts(&[post("1.0", "U_BOT", request)], Some("U_BOT")), Some(Lang::Ja));
        let one_line = ":robot_face: request from <#C1> ([link](https://x)) [OPS-78](https://l) 投稿を日本語に";
        assert_eq!(from_posts(&[post("1.0", "U_BOT", one_line)], Some("U_BOT")), Some(Lang::Ja), "Slack may give it as one line");
        let english = ":robot_face: request from <#C1> ([link](https://x))\n\nPlease check the deploy script for errors";
        assert_eq!(from_posts(&[post("1.0", "U_BOT", english)], Some("U_BOT")), Some(Lang::En));
        assert_eq!(from_posts(&[post("1.0", "U_BOT", "Working on it, will report back")], Some("U_BOT")), None);
    }

    /// 2026-12-07: the Owner pasted another Claude's English report into a Japanese thread, and the
    /// thread turned English. A long post in another language than its writer's does not switch it; a
    /// short one does, and so does a long one in the writer's own language.
    #[test]
    fn a_long_post_pasted_in_another_language_does_not_switch_the_thread() {
        let report = "Before restarting, I saved the read-only records, then stopped and restarted the task.\n\
                      The main finding: the old agentgw process was still running but frozen\n\
                      • It wrote its last line at 01:37:42 JST.\n\
                      • Its connection to dock had been closed from the dock end, and it never noticed.";
        note_person("C_TL_PASTE", "1.1", Some("U_OWNER"), "nucbox の結果を見て");
        note_person("C_TL_PASTE", "1.1", Some("U_OWNER"), report);
        assert_eq!(recorded("C_TL_PASTE", "1.1"), Some(Lang::Ja), "a pasted report");
        assert_eq!(recorded(USER, "U_OWNER"), Some(Lang::Ja));
        // In another thread too: the Owner's own language goes by their own words
        note_person("C_TL_PASTE2", "2.1", Some("U_OWNER"), report);
        assert_eq!(recorded("C_TL_PASTE2", "2.1"), None, "nothing said: the thread is read or goes by the usual");
        // Their own short line in English does switch
        note_person("C_TL_PASTE", "1.1", Some("U_OWNER"), "let's continue in English please");
        assert_eq!(recorded("C_TL_PASTE", "1.1"), Some(Lang::En));
        note_person("C_TL_PASTE", "1.1", Some("U_OWNER"), report);
        assert_eq!(recorded("C_TL_PASTE", "1.1"), Some(Lang::En), "a long post in their language now counts");
    }

    #[test]
    fn a_read_thread_skips_a_long_post_pasted_in_another_language() {
        let report = "Before restarting, I saved the read-only records.\nThe main finding: it was frozen.\n\
                      • It wrote its last line at 01:37:42 JST.\n• Its connection had been closed from the far end.";
        set("C_TL_ELSEWHERE", "9.9", Lang::Ja);
        put(USER, "U_OWNER", Lang::Ja, false);
        let posts = vec![post("1.1", "U_OWNER", "これを調べて"), post("1.2", "U_OWNER", report)];
        assert_eq!(from_posts(&posts, Some("U_BOT")), Some(Lang::Ja));
    }

    #[test]
    fn with_nobody_on_record_a_long_first_post_decides() {
        let long = "Please look into why the machine stopped answering last night.\nCheck the logs first.\n\
                    Then the service settings.\nThen tell me what you found.";
        note_person("C_TL_FIRST", "1.1", Some("U_NEW"), long);
        assert_eq!(recorded("C_TL_FIRST", "1.1"), Some(Lang::En));
    }

    fn delivered(channel: &str, kind: crate::chat::DeliveryKind, text: &str) -> crate::chat::InboundMsg {
        crate::bridge::asks::AgentDelivery { scheduled: None,
            channel: channel.into(),
            thread_ts: "1.1".into(),
            ts: "1.2".into(),
            text: text.into(),
            origin_channel: None,
            origin_thread: None,
            kind,
            needs_human: false,
            quotes: Default::default(),
            auto_title: None,
            files: Vec::new(),
        }
        .into()
    }

    /// A reminder for the agent (English) once turned a Japanese thread English: the list that
    /// followed came out in English. Only a request says what a thread is in.
    #[tokio::test]
    async fn only_a_request_from_an_agent_says_the_threads_language() {
        use crate::chat::DeliveryKind;
        let english = "agentgw: it is time for the list. The Owner is following this thread";
        for (ch, kind) in [("C_TL_NOTICE", DeliveryKind::Notice), ("C_TL_REPLY", DeliveryKind::Reply)] {
            set(ch, "1.1", Lang::Ja);
            scoped_inbound(&delivered(ch, kind, english), async {}).await;
            assert_eq!(recorded(ch, "1.1"), Some(Lang::Ja), "{kind:?}");
        }
        set("C_TL_ASK", "1.1", Lang::Ja);
        scoped_inbound(&delivered("C_TL_ASK", DeliveryKind::Ask, "Please check the deploy script for errors"), async {}).await;
        assert_eq!(recorded("C_TL_ASK", "1.1"), Some(Lang::En), "a request does");
    }

    /// 2026-12-06: the Owner sent a bare `account` in a thread where only commands and our English
    /// replies had been posted. An earlier read had put English on record from the fallback of its day,
    /// and every read after it, finding nothing, kept that: the list came out in English three times.
    /// A read that finds nothing goes by the language people usually write in.
    #[tokio::test]
    async fn a_read_that_finds_nothing_does_not_keep_an_older_reads_guess() {
        let mut chat = crate::chat::fake::FakeChat::default();
        chat.msgs = vec![
                post("1796520108.790619", "U_OWNER", "<@U_BOT> account"),
                post("1796520109.631089", "U_BOT", "*Accounts on dock* the default account is not signed in yet"),
                post("1796521538.405909", "U_OWNER", "account"),
        ];
        open(None, std::sync::Arc::new(chat), Some("U_BOT".into()));
        set("C_TL_OTHER", "9.9", Lang::Ja); // the Owner wrote Japanese elsewhere
        put("C_TL_CMD", "1796520108.790619", Lang::En, true);
        book().rows.get_mut(&key("C_TL_CMD", "1796520108.790619")).unwrap().at = 0; // read long ago
        assert_eq!(of("C_TL_CMD", "1796520108.790619", None).await, Lang::Ja);
        assert_eq!(recorded("C_TL_CMD", "1796520108.790619"), Some(Lang::Ja));
    }

    /// Two reads of a thread with nothing on record: the second goes by the usual language while the
    /// first reads. It used to fetch that fallback with the book still locked, and the book's lock does
    /// not re-enter, so the second read hung for good (three machines stopped answering, 2026-12-06).
    /// Run on a thread of its own so a hang fails the test instead of stopping the run.
    #[test]
    fn a_second_read_of_the_same_new_thread_does_not_hang() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            open(None, std::sync::Arc::new(crate::chat::fake::FakeChat::default()), None);
            set("C_TL_ELSE", "1.1", Lang::Ja);
            book().reading.insert(key("C_TL_NEW", "2.2")); // the first read is under way
            let _ = tx.send(rt.block_on(of("C_TL_NEW", "2.2", None)));
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("the second read hung");
        assert_eq!(got, Lang::Ja);
    }

    /// What no thread says goes by what people wrote, not by requests between agents.
    #[test]
    fn a_request_between_agents_is_not_how_people_write() {
        note("C_TL_U1", "1.1", "これを調べてください");
        assert_eq!(usual(), Lang::Ja, "nobody wrote yet: all there is to go by");
        note_person("C_TL_U2", "2.1", Some("U1"), "please make it english now");
        std::thread::sleep(std::time::Duration::from_millis(3));
        note("C_TL_U1", "1.2", "これも調べてください");
        assert_eq!((usual(), person("U1"), person("U2")), (Lang::En, Lang::En, Lang::En));
        assert_eq!(recorded("C_TL_U1", "1.2"), Some(Lang::Ja), "its thread still is");
    }

    /// The book holds so many threads: a person who has not written for long is not dropped for a newer one,
    /// and is still known after a restart.
    #[test]
    fn a_person_stays_in_a_full_book_and_over_a_restart() {
        let dir = std::env::temp_dir().join("thread-lang-people");
        std::fs::create_dir_all(&dir).unwrap();
        let api = || Arc::new(crate::chat::fake::FakeChat::default()) as Arc<dyn Chat>;
        open(Some(dir.clone()), api(), None);
        note_person("C_TL_F", "0.1", Some("U1"), "please make it english now");
        for i in 0..MAX {
            book().rows.insert(key("C_TL_F", &format!("{i}.2")), Row { lang: Lang::Ja, at: now_ms() + 10 + i as u64, read: false });
        }
        set("C_TL_F", "9.9", Lang::Ja);
        assert!(book().rows.len() <= MAX);
        *book() = Book::default();
        open(Some(dir), api(), None);
        assert_eq!((usual(), person("U1")), (Lang::En, Lang::En));
    }
}
