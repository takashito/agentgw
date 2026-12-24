//! Owner To-dos: a post the agent marks `owner_todo` (a request for the Owner to do something) goes into
//! the Owner's Slack To-do list, and is marked completed once the Owner writes in that thread after it,
//! or the thread ends.
//!
//! Slack has no public API for a person's To-do list, and an app cannot be granted one. Slack's own web
//! client does it with the person's web sign-in (a `xoxc-` token and the `d` cookie), so this does the
//! same with the Owner's: `agentgw todos` (`crate::setup::todos`) takes their sign-in from their browser,
//! checks it, and saves it to [`LOGIN_FILE`] (owner only). **It is not a supported use of Slack** and may
//! stop working; when it does, this says so once and stops.
//!
//! **That sign-in can do anything the Owner can.** So the only calls this can make are the four in
//! [`Call`] — add one item, complete one item, delete one item (only items this added), and check the
//! sign-in. The calls that act on the whole list are not named anywhere in the code, and a test keeps it
//! so. No agent tool reaches this: the bridge alone calls it, for posts in the channels set in
//! `AGENTGW_OWNER_TODOS` (off when unset; `all` = every channel this Bridge works in). Only the gateway
//! holds the sign-in.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::log::LogCtx;

/// The Owner's web sign-in: `{"token": "xoxc-…", "cookie": "xoxd-…"}`, owner-only.
pub const LOGIN_FILE: &str = "owner-web-login.json";
/// The items this added and has not completed yet, and whether the sign-in was reported ended.
pub const BOOK_FILE: &str = "owner-todos.json";
/// At most this many items added in an hour: a stop for an agent posting in a loop, set well above the
/// busiest hour seen (34 marked posts).
pub const MAX_PER_HOUR: usize = 60;

/// Every call this can make. **Nothing else can be sent**: the method name comes only from here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    /// Put one message into the To-do list.
    Add,
    /// Mark one message's item completed.
    Complete,
    /// Remove one message's item.
    Delete,
    /// Read who the sign-in belongs to (changes nothing).
    Check,
}

impl Call {
    pub const ALL: [Call; 4] = [Call::Add, Call::Complete, Call::Delete, Call::Check];

    pub fn method(self) -> &'static str {
        match self {
            Call::Add => "saved.add",
            Call::Complete => "saved.update",
            Call::Delete => "saved.delete",
            Call::Check => "auth.test",
        }
    }

    /// The form fields, for the one message the call is about.
    fn fields(self, item: Option<&Item>) -> Vec<(&'static str, String)> {
        let Some(i) = item else { return Vec::new() };
        let mut f = vec![("item_type", "message".to_string()), ("item_id", i.channel.clone()), ("ts", i.ts.clone())];
        match self {
            Call::Add => f.push(("todo_state", "to_do".into())),
            Call::Complete => {
                f.push(("mark", "completed".into()));
                f.push(("todo_state", "completed".into()));
            }
            Call::Delete | Call::Check => {}
        }
        f
    }
}

/// Why a call did not go through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebError {
    /// No sign-in, or Slack says it has ended: the Owner has to sign in again.
    SignedOut(String),
    /// Anything else (Slack refused this one call, the network, a changed API).
    Failed(String),
}

impl WebError {
    /// Slack's answer, read: the errors that mean the sign-in is gone.
    pub fn from_slack(error: &str) -> Self {
        match error {
            "invalid_auth" | "not_authed" | "token_revoked" | "token_expired" | "account_inactive" => {
                WebError::SignedOut(error.to_string())
            }
            e => WebError::Failed(e.to_string()),
        }
    }
}

/// Sends one call with the Owner's web sign-in.
#[async_trait]
pub trait OwnerWeb: Send + Sync {
    async fn call(&self, call: Call, item: Option<&Item>) -> Result<serde_json::Value, WebError>;
    /// Something that changes when the Owner signs in again (to report an ended sign-in once per sign-in).
    fn login_version(&self) -> String;
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Login {
    pub token: String,
    pub cookie: String,
}

/// The real one: `curl`, with the secrets handed over on its standard input (not on its command line,
/// which other users of the machine can read).
pub struct CurlWeb {
    login: PathBuf,
}

impl CurlWeb {
    pub fn new(dir: &crate::state_dir::StateDir) -> Self {
        Self { login: dir.join(LOGIN_FILE) }
    }
}

/// One line of a curl config: `name = "value"`, the value quoted the way curl reads it.
pub(crate) fn curl_line(name: &str, value: &str) -> String {
    let v = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("{name} = \"{v}\"\n")
}

impl Login {
    /// The sign-in saved in `dir`, if there is a readable one.
    pub fn saved(dir: &crate::state_dir::StateDir) -> Option<Login> {
        serde_json::from_str(&std::fs::read_to_string(dir.join(LOGIN_FILE)).ok()?).ok()
    }

    /// Saved for the owner of the file alone, from the moment it exists.
    pub fn save(&self, dir: &crate::state_dir::StateDir) -> std::io::Result<()> {
        crate::state_dir::write_atomic_mode(&dir.join(LOGIN_FILE), &serde_json::to_string(self)?, Some(0o600))
    }
}

#[async_trait]
impl OwnerWeb for CurlWeb {
    async fn call(&self, call: Call, item: Option<&Item>) -> Result<serde_json::Value, WebError> {
        let text = std::fs::read_to_string(&self.login).map_err(|_| WebError::SignedOut("no sign-in saved".into()))?;
        let login: Login =
            serde_json::from_str(&text).map_err(|_| WebError::SignedOut("the saved sign-in is unreadable".into()))?;
        let mut config = String::new();
        config += &curl_line("url", &format!("https://slack.com/api/{}", call.method()));
        config += &curl_line("header", &format!("Cookie: d={}", login.cookie));
        config += &curl_line("form-string", &format!("token={}", login.token));
        for (k, v) in call.fields(item) {
            config += &curl_line("form-string", &format!("{k}={v}"));
        }
        let mut child = tokio::process::Command::new("curl")
            .args(["-sS", "--max-time", "20", "-K", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| WebError::Failed(format!("curl did not start: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            stdin.write_all(config.as_bytes()).await.map_err(|e| WebError::Failed(e.to_string()))?;
        }
        let out = child.wait_with_output().await.map_err(|e| WebError::Failed(e.to_string()))?;
        if !out.status.success() {
            return Err(WebError::Failed(format!("curl: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        let v: serde_json::Value =
            serde_json::from_slice(&out.stdout).map_err(|_| WebError::Failed("Slack's answer is not JSON".into()))?;
        match v["ok"].as_bool() {
            Some(true) => Ok(v),
            _ => Err(WebError::from_slack(v["error"].as_str().unwrap_or("unknown"))),
        }
    }

    fn login_version(&self) -> String {
        std::fs::metadata(&self.login)
            .and_then(|m| m.modified())
            .map(|t| format!("{t:?}"))
            .unwrap_or_default()
    }
}

/// One message this put into the To-do list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub channel: String,
    pub thread_ts: String,
    pub ts: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Book {
    #[serde(default)]
    open: Vec<Item>,
    /// The sign-in (its [`OwnerWeb::login_version`]) already reported as ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    told_signed_out: Option<String>,
}

/// The setting: which channels ([`channels_from`]).
pub const SETTING: &str = "AGENTGW_OWNER_TODOS";
/// The value of [`SETTING`] that `agentgw todos` writes: every channel.
pub const ALL: &str = "all";

/// Whether the feature is on, and for which channels: `AGENTGW_OWNER_TODOS=all` or `C0…,C1…` (unset / `off` = off).
pub fn channels_from(value: Option<&str>) -> Vec<String> {
    let v = value.unwrap_or("").trim();
    if v.is_empty() || matches!(v.to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no") {
        return Vec::new();
    }
    v.split(',').map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).collect()
}

/// A setting as it is now: the `.env` first, then the environment.
pub fn setting(dir: &crate::state_dir::StateDir, key: &str) -> Option<String> {
    let file = dir.load_env().unwrap_or_default();
    file.into_iter().find(|(k, _)| k == key).map(|(_, v)| v).or_else(|| std::env::var(key).ok())
}

/// What to do about the Owner's To-dos. Shared, so the slow calls run off the main loop.
pub struct OwnerTodos {
    /// The channels, when they were given. `None`: [`SETTING`], read each time, so that `agentgw todos`
    /// takes effect without a restart.
    channels: Option<Vec<String>>,
    /// Where the Owner signs in again (said in the notice when the sign-in ends). Empty: the setting
    /// `AGENTGW_OWNER_TODOS_SIGNIN_URL`, or else the command that does it.
    signin_url: String,
    web: Arc<dyn OwnerWeb>,
    chat: crate::chat::ChatRef,
    dir: crate::state_dir::StateDir,
    book: Mutex<Book>,
    /// When the last items were added (ms), for [`MAX_PER_HOUR`].
    added: Mutex<VecDeque<u64>>,
}

pub type OwnerTodosRef = Arc<OwnerTodos>;

impl OwnerTodos {
    pub fn new(
        channels: Vec<String>,
        signin_url: String,
        web: Arc<dyn OwnerWeb>,
        chat: crate::chat::ChatRef,
        dir: crate::state_dir::StateDir,
    ) -> Self {
        let book = serde_json::from_value(dir.read_json_or(BOOK_FILE, serde_json::json!({}))).unwrap_or_default();
        Self { channels: Some(channels), signin_url, web, chat, dir, book: Mutex::new(book), added: Mutex::new(VecDeque::new()) }
    }

    /// Follows the settings of `dir`, whatever they are at the time.
    pub fn following(dir: crate::state_dir::StateDir, web: Arc<dyn OwnerWeb>, chat: crate::chat::ChatRef) -> Self {
        Self { channels: None, ..Self::new(Vec::new(), String::new(), web, chat, dir) }
    }

    fn channels(&self) -> Vec<String> {
        match &self.channels {
            Some(c) => c.clone(),
            None => channels_from(setting(&self.dir, SETTING).as_deref()),
        }
    }

    pub fn on_in(&self, channel: &str) -> bool {
        self.channels().iter().any(|c| c == channel || c == ALL)
    }

    /// The items still open (for tests and logs).
    pub fn open_items(&self) -> Vec<Item> {
        self.book.lock().map(|b| b.open.clone()).unwrap_or_default()
    }

    fn save(&self, book: &Book) {
        if let Ok(v) = serde_json::to_value(book) {
            let _ = self.dir.write_json_atomic(BOOK_FILE, &v);
        }
    }

    /// The agent marked this post `owner_todo`: put it into the Owner's To-do list.
    pub async fn add(&self, item: Item, now_ms: u64) -> Result<(), String> {
        let ctx = log_ctx(&item);
        if !self.on_in(&item.channel) {
            ctx.info("bridge", "owner_todo ignored: Owner To-dos are not on for this channel");
            return Err("Owner To-dos are not on for this channel".into());
        }
        {
            let mut added = self.added.lock().map_err(|_| "lock".to_string())?;
            while added.front().is_some_and(|&t| now_ms.saturating_sub(t) > 3_600_000) {
                added.pop_front();
            }
            if added.len() >= MAX_PER_HOUR {
                ctx.info("bridge", "owner_todo not added: the hourly limit is reached");
                return Err(format!("not added: at most {MAX_PER_HOUR} To-dos an hour"));
            }
            added.push_back(now_ms);
        }
        match self.web.call(Call::Add, Some(&item)).await {
            Ok(_) => {
                ctx.info("bridge", &format!("owner_todo added for {}", item.ts));
                if let Ok(mut b) = self.book.lock() {
                    if !b.open.contains(&item) {
                        b.open.push(item.clone());
                    }
                    self.save(&b);
                }
                // One To-do per thread: the post carries every open request, so the older ones are done
                self.complete_where(|i| {
                    i.channel == item.channel && i.thread_ts == item.thread_ts && ts_before(&i.ts, &item.ts)
                })
                .await;
                Ok(())
            }
            // Keep the older ones, so the thread is not left with none
            Err(e) => Err(self.failed(&item.channel, &ctx, "add", e).await),
        }
    }

    /// The Owner wrote in a thread: what this added there before that post is done.
    pub async fn owner_wrote(&self, channel: &str, thread_ts: &str, ts: &str) {
        self.complete_where(|i| i.channel == channel && i.thread_ts == thread_ts && ts_before(&i.ts, ts)).await;
    }

    /// The thread ended: what this added there is done.
    pub async fn thread_ended(&self, channel: &str, thread_ts: &str) {
        self.complete_where(|i| i.channel == channel && i.thread_ts == thread_ts).await;
    }

    async fn complete_where(&self, pick: impl Fn(&Item) -> bool) {
        let due: Vec<Item> = self.book.lock().map(|b| b.open.iter().filter(|i| pick(i)).cloned().collect()).unwrap_or_default();
        for item in due {
            let ctx = log_ctx(&item);
            match self.web.call(Call::Complete, Some(&item)).await {
                Ok(_) => {
                    ctx.info("bridge", &format!("owner_todo completed for {}", item.ts));
                    self.forget(&item);
                }
                // The Owner removed it themselves, or the message is gone: nothing left to complete
                Err(WebError::Failed(e)) if matches!(e.as_str(), "not_found" | "item_not_found" | "message_not_found") => {
                    ctx.info("bridge", &format!("owner_todo for {} was gone already ({e})", item.ts));
                    self.forget(&item);
                }
                Err(e) => {
                    let _ = self.failed(&item.channel, &ctx, "complete", e).await;
                }
            }
        }
    }

    /// Remove one item this added (to clean up after a trial). Refused for anything it did not add.
    pub async fn delete(&self, item: &Item) -> Result<(), String> {
        let ours = self.book.lock().map(|b| b.open.contains(item)).unwrap_or(false);
        if !ours {
            return Err("not deleted: this is not an item agentgw added".into());
        }
        let ctx = log_ctx(item);
        match self.web.call(Call::Delete, Some(item)).await {
            Ok(_) => {
                self.forget(item);
                Ok(())
            }
            Err(e) => Err(self.failed(&item.channel, &ctx, "delete", e).await),
        }
    }

    /// The daily look at the sign-in.
    pub async fn check(&self) {
        // On everywhere: no channel is the one to say it in, so the Owner is told directly
        let owner = || crate::bridge::state::Access::load(&self.dir).owner;
        let Some(channel) = self.channels().first().map(|c| if c == ALL { owner() } else { c.clone() }) else { return };
        let ctx = LogCtx::default();
        match self.web.call(Call::Check, None).await {
            Ok(_) => ctx.info("bridge", "owner_todo sign-in checked: still signed in"),
            Err(e) => {
                let _ = self.failed(&channel, &ctx, "check", e).await;
            }
        }
    }

    fn forget(&self, item: &Item) {
        if let Ok(mut b) = self.book.lock() {
            b.open.retain(|i| i != item);
            self.save(&b);
        }
    }

    /// Log a failed call; when the sign-in has ended, tell the channel once per sign-in. Returns what
    /// to tell the agent.
    async fn failed(&self, channel: &str, ctx: &LogCtx, what: &str, e: WebError) -> String {
        match e {
            WebError::Failed(e) => {
                ctx.error("bridge", &format!("owner_todo {what} failed: {e}"));
                format!("the To-do could not be changed: {e}")
            }
            WebError::SignedOut(e) => {
                ctx.error("bridge", &format!("owner_todo {what}: the Owner's sign-in has ended ({e})"));
                let version = self.web.login_version();
                let first = self
                    .book
                    .lock()
                    .map(|mut b| {
                        let first = b.told_signed_out.as_deref() != Some(version.as_str());
                        if first {
                            b.told_signed_out = Some(version.clone());
                            self.save(&b);
                        }
                        first
                    })
                    .unwrap_or(false);
                if first {
                    let url = match self.signin_url.is_empty() {
                        true => setting(&self.dir, "AGENTGW_OWNER_TODOS_SIGNIN_URL").unwrap_or_default(),
                        false => self.signin_url.clone(),
                    };
                    // For the Owner, so in the language they last wrote in
                    let owner = crate::bridge::state::Access::load(&self.dir).owner;
                    let text = crate::i18n::with(crate::bridge::thread_lang::person(&owner), || signed_out_notice(&url));
                    if let Err(e) = self.chat.post_message(channel, &text, None).await {
                        ctx.error("bridge", &format!("owner_todo: the signed-out notice did not post: {e}"));
                    }
                }
                "the To-do could not be added: the Owner's Slack sign-in for To-dos has ended".into()
            }
        }
    }
}

/// The notice when the Owner's sign-in has ended (posted once per sign-in, in the channel).
pub fn signed_out_notice(url: &str) -> String {
    let command = crate::cli::command("todos");
    let how = match url.is_empty() {
        true => crate::t!(
            "To start again, run `{command}` on the gateway and sign in once more. To stop using it, run `{command} off`.",
            "また使うには、ゲートウェイで `{command}` を実行して、もう一度サインインしてください。やめるには `{command} off` を実行します。"
        ),
        false => crate::t!("Open {url} and sign in to Slack again.", "{url} を開いて、もう一度 Slack にサインインしてください。"),
    };
    crate::t!(
        "Your Slack To-do list no longer gets what needs you: the Slack sign-in agentgw used for it has ended. Everything else keeps working. {how}",
        "Slack の To-do に用件が入らなくなりました。そのために使っていた Slack のサインインが切れたためです。ほかの機能はそのまま動いています。{how}"
    )
}

/// Whether Slack timestamp `a` is before `b`.
fn ts_before(a: &str, b: &str) -> bool {
    let n = |s: &str| s.parse::<f64>().unwrap_or(0.0);
    n(a) < n(b)
}

fn log_ctx(item: &Item) -> LogCtx {
    LogCtx { session_id: None, thread_key: Some(crate::chat::ThreadKey::new(&item.channel, &item.thread_ts)) }
}

#[cfg(test)]
pub mod fake {
    use super::*;

    /// Records the calls; answers with what it is told.
    #[derive(Default)]
    pub struct FakeWeb {
        pub calls: Mutex<Vec<(Call, Option<Item>)>>,
        pub answer: Mutex<Option<WebError>>,
        pub version: Mutex<String>,
    }

    #[async_trait]
    impl OwnerWeb for FakeWeb {
        async fn call(&self, call: Call, item: Option<&Item>) -> Result<serde_json::Value, WebError> {
            self.calls.lock().unwrap().push((call, item.cloned()));
            match self.answer.lock().unwrap().clone() {
                Some(e) => Err(e),
                None => Ok(serde_json::json!({"ok": true})),
            }
        }
        fn login_version(&self) -> String {
            self.version.lock().unwrap().clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeWeb;
    use super::*;
    use crate::chat::fake::FakeChat;

    fn item(thread: &str, ts: &str) -> Item {
        Item { channel: "C_COS".into(), thread_ts: thread.into(), ts: ts.into() }
    }

    fn setup() -> (OwnerTodos, Arc<FakeWeb>, Arc<FakeChat>, tempdir_lite::Dir) {
        let tmp = tempdir_lite::Dir::new();
        let web = Arc::new(FakeWeb::default());
        let chat = Arc::new(FakeChat::default());
        let t = OwnerTodos::new(
            vec!["C_COS".into()],
            "https://signin.example".into(),
            web.clone(),
            chat.clone(),
            crate::state_dir::StateDir::at(tmp.path().to_path_buf()),
        );
        (t, web, chat, tmp)
    }

    mod tempdir_lite {
        pub struct Dir(std::path::PathBuf);
        impl Dir {
            pub fn new() -> Self {
                let p = std::env::temp_dir().join(format!(
                    "agentgw-owner-todos-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
                ));
                std::fs::create_dir_all(&p).unwrap();
                Dir(p)
            }
            pub fn path(&self) -> &std::path::Path {
                &self.0
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    /// Only the four calls can be made, and the calls that act on the whole list are not named
    /// anywhere in this file (built from pieces here, so this test does not name them either).
    #[test]
    fn only_the_four_calls_exist() {
        let names: Vec<&str> = Call::ALL.iter().map(|c| c.method()).collect();
        assert_eq!(names, ["saved.add", "saved.update", "saved.delete", "auth.test"]);
        let source = include_str!("owner_todos.rs");
        for word in ["markCompleted", "clearCompleted", "bulkUpdate", "bulkDelete"] {
            let call = format!("saved.{word}");
            assert!(!source.contains(&call), "{call} must not appear in the code");
        }
    }

    #[test]
    fn off_unless_channels_are_named() {
        assert!(channels_from(None).is_empty());
        assert!(channels_from(Some("")).is_empty());
        assert!(channels_from(Some("off")).is_empty());
        assert_eq!(channels_from(Some("C1, C2")), vec!["C1", "C2"]);
    }

    /// `agentgw todos` turns it on and off while the bridge runs: the setting is read each time.
    #[tokio::test]
    async fn the_setting_takes_effect_without_a_restart() {
        let tmp = tempdir_lite::Dir::new();
        let dir = crate::state_dir::StateDir::at(tmp.path().to_path_buf());
        let (web, chat) = (Arc::new(FakeWeb::default()), Arc::new(FakeChat::default()));
        let t = OwnerTodos::following(dir.clone(), web.clone(), chat.clone());
        let on = |value: &str| {
            dir.write_atomic(".env", &format!("{SETTING}={value}\n")).unwrap();
            (t.on_in("C1"), t.on_in("C2"))
        };
        assert_eq!(on("off"), (false, false));
        assert_eq!(on("all"), (true, true));
        assert_eq!(on("C1"), (true, false), "a list of channels, as before");
        // On everywhere: an ended sign-in found by the daily look is told to the Owner
        on("all");
        dir.write_atomic("access.json", r#"{"owner":"U1"}"#).unwrap();
        *web.answer.lock().unwrap() = Some(WebError::SignedOut("invalid_auth".into()));
        t.check().await;
        assert!(chat.calls()[0].starts_with("post U1 - ") && chat.calls()[0].contains("agentgw todos"), "{:?}", chat.calls());
        on("off");
        t.check().await;
        assert_eq!(chat.calls().len(), 1);
    }

    #[test]
    fn the_fields_name_one_message() {
        let i = item("1.0", "2.0");
        let add = Call::Add.fields(Some(&i));
        assert!(add.contains(&("item_type", "message".into())));
        assert!(add.contains(&("item_id", "C_COS".into())));
        assert!(add.contains(&("ts", "2.0".into())));
        assert!(add.contains(&("todo_state", "to_do".into())));
        assert!(!add.iter().any(|(k, _)| *k == "date_due"), "no due date");
        let done = Call::Complete.fields(Some(&i));
        assert!(done.contains(&("mark", "completed".into())));
        assert!(Call::Check.fields(None).is_empty());
    }

    #[tokio::test]
    async fn added_then_completed_when_the_owner_writes_after_it() {
        let (t, web, _chat, _tmp) = setup();
        t.add(item("1.0", "2.0"), 0).await.unwrap();
        assert_eq!(t.open_items(), vec![item("1.0", "2.0")]);
        // A post before it does not complete it
        t.owner_wrote("C_COS", "1.0", "1.5").await;
        assert_eq!(t.open_items().len(), 1);
        // Another thread does not either
        t.owner_wrote("C_COS", "9.0", "3.0").await;
        assert_eq!(t.open_items().len(), 1);
        t.owner_wrote("C_COS", "1.0", "3.0").await;
        assert!(t.open_items().is_empty());
        let calls: Vec<Call> = web.calls.lock().unwrap().iter().map(|(c, _)| *c).collect();
        assert_eq!(calls, [Call::Add, Call::Complete]);
    }

    #[tokio::test]
    async fn a_new_one_in_the_same_thread_completes_the_older_ones() {
        let (t, web, _chat, _tmp) = setup();
        t.add(item("1.0", "2.0"), 0).await.unwrap();
        t.add(item("9.0", "2.5"), 0).await.unwrap();
        t.add(item("1.0", "3.0"), 0).await.unwrap();
        // The other thread keeps its own
        assert_eq!(t.open_items(), vec![item("9.0", "2.5"), item("1.0", "3.0")]);
        let calls = web.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            [
                (Call::Add, Some(item("1.0", "2.0"))),
                (Call::Add, Some(item("9.0", "2.5"))),
                (Call::Add, Some(item("1.0", "3.0"))),
                (Call::Complete, Some(item("1.0", "2.0"))),
            ]
        );
    }

    #[tokio::test]
    async fn the_older_one_stays_when_the_new_one_is_not_added() {
        let (t, web, _chat, _tmp) = setup();
        t.add(item("1.0", "2.0"), 0).await.unwrap();
        *web.answer.lock().unwrap() = Some(WebError::Failed("ratelimited".into()));
        assert!(t.add(item("1.0", "3.0"), 0).await.is_err());
        assert_eq!(t.open_items(), vec![item("1.0", "2.0")]);
        let calls: Vec<Call> = web.calls.lock().unwrap().iter().map(|(c, _)| *c).collect();
        assert_eq!(calls, [Call::Add, Call::Add]);
    }

    #[tokio::test]
    async fn only_what_it_added_is_completed() {
        // A To-do in the thread that agentgw did not add (the Owner's own) is not in the record: not touched
        let (t, web, _chat, _tmp) = setup();
        t.add(item("1.0", "3.0"), 0).await.unwrap();
        let calls = web.calls.lock().unwrap().clone();
        assert_eq!(calls, [(Call::Add, Some(item("1.0", "3.0")))]);
    }

    #[tokio::test]
    async fn completed_when_the_thread_ends() {
        let (t, _web, _chat, _tmp) = setup();
        t.add(item("1.0", "2.0"), 0).await.unwrap();
        t.add(item("1.0", "4.0"), 0).await.unwrap();
        t.thread_ended("C_COS", "1.0").await;
        assert!(t.open_items().is_empty());
    }

    #[tokio::test]
    async fn other_channels_are_left_alone() {
        let (t, web, _chat, _tmp) = setup();
        let other = Item { channel: "C_OTHER".into(), thread_ts: "1.0".into(), ts: "2.0".into() };
        assert!(t.add(other, 0).await.is_err());
        assert!(web.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_record_survives_a_restart() {
        let (t, _web, _chat, tmp) = setup();
        t.add(item("1.0", "2.0"), 0).await.unwrap();
        let again = OwnerTodos::new(
            vec!["C_COS".into()],
            String::new(),
            Arc::new(FakeWeb::default()),
            Arc::new(FakeChat::default()),
            crate::state_dir::StateDir::at(tmp.path().to_path_buf()),
        );
        assert_eq!(again.open_items(), vec![item("1.0", "2.0")]);
    }

    #[tokio::test]
    async fn an_hourly_limit() {
        let (t, _web, _chat, _tmp) = setup();
        for n in 0..MAX_PER_HOUR {
            t.add(item("1.0", &format!("{}.0", n + 2)), 1000).await.unwrap();
        }
        assert!(t.add(item("1.0", "99.0"), 2000).await.is_err());
        // An hour on, it adds again
        assert!(t.add(item("1.0", "99.0"), 3_700_000).await.is_ok());
    }

    #[tokio::test]
    async fn delete_only_what_it_added() {
        let (t, web, _chat, _tmp) = setup();
        assert!(t.delete(&item("1.0", "2.0")).await.is_err());
        assert!(web.calls.lock().unwrap().is_empty());
        t.add(item("1.0", "2.0"), 0).await.unwrap();
        t.delete(&item("1.0", "2.0")).await.unwrap();
        assert!(t.open_items().is_empty());
    }

    /// When the sign-in has ended, the channel is told once — not again for the same sign-in, and
    /// again after the Owner signs in anew and that one ends too.
    #[tokio::test]
    async fn an_ended_sign_in_is_told_once() {
        let (t, web, chat, _tmp) = setup();
        *web.answer.lock().unwrap() = Some(WebError::SignedOut("invalid_auth".into()));
        *web.version.lock().unwrap() = "v1".into();
        assert!(t.add(item("1.0", "2.0"), 0).await.is_err());
        t.check().await;
        let posts = chat.calls();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].starts_with("post C_COS - "), "{posts:?}");
        assert!(posts[0].contains("https://signin.example"), "{posts:?}");
        *web.version.lock().unwrap() = "v2".into();
        t.check().await;
        assert_eq!(chat.calls().len(), 2);
    }

    #[test]
    fn slack_errors_that_mean_signed_out() {
        assert_eq!(WebError::from_slack("invalid_auth"), WebError::SignedOut("invalid_auth".into()));
        assert_eq!(WebError::from_slack("token_revoked"), WebError::SignedOut("token_revoked".into()));
        assert_eq!(WebError::from_slack("ratelimited"), WebError::Failed("ratelimited".into()));
    }

    #[test]
    fn curl_config_quotes_values() {
        assert_eq!(curl_line("form-string", "a\"b\\c"), "form-string = \"a\\\"b\\\\c\"\n");
    }
}
