//! Owner To-dos: a post the agent marks `owner_todo` (a request for the Owner to do something) goes into
//! the Owner's Slack To-do list, and is marked completed once the Owner writes in that thread after it,
//! or the thread ends.
//!
//! It takes the Owner's **user token** of the Slack app ([`TOKEN`] in `.env`), with the two permissions
//! `todos:read` and `todos:write`: Slack lets an app reach only the To-dos of the person who gave it one.
//! The installer and `agentgw todos` (`crate::setup::todos`) ask for it. The calls are the ones in
//! [`Call`]; Slack has none to delete a To-do. No agent tool reaches this: the bridge alone calls it, for
//! posts in the channels set in `AGENTGW_OWNER_TODOS` (off when unset; `all` = every channel this Bridge
//! works in). Only the gateway holds the token.
//!
//! Before Slack offered this, the Owner's web sign-in ([`WebSignIn`]) did it. A gateway set up that way
//! goes on with it until a user token is saved.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::log::LogCtx;

/// The `.env` key of the Owner's user token (`xoxp-…`).
pub const TOKEN: &str = "SLACK_USER_TOKEN";
/// Why a token of another person is not used.
const NOT_THE_OWNERS: &str = "the user token is not the Owner's";
/// The permissions that token needs.
pub const SCOPES: [&str; 2] = ["todos:read", "todos:write"];
/// The web sign-in of the earlier way: `{"token": "xoxc-…", "cookie": "xoxd-…"}`, owner-only.
pub const LOGIN_FILE: &str = "owner-web-login.json";
/// The items this added and has not completed yet, and whether the sign-in was reported ended.
pub const BOOK_FILE: &str = "owner-todos.json";
/// At most this many items added in an hour: a stop for an agent posting in a loop, set well above the
/// busiest hour seen (34 marked posts).
pub const MAX_PER_HOUR: usize = 60;

/// What this does to the list, one item at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    /// Put one message into the To-do list.
    Add,
    /// Mark one message's item completed.
    Complete,
    /// Whether the list can still be reached (changes nothing).
    Check,
}

/// Why a call did not go through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TodoError {
    /// No token, or Slack no longer takes it: the Owner has to set it up again.
    SignedOut(String),
    /// Anything else (Slack refused this one call, the network).
    Failed(String),
}

impl TodoError {
    /// Slack's answer, read: the errors that a new token puts right.
    pub fn from_slack(error: &str) -> Self {
        match error {
            "invalid_auth" | "not_authed" | "token_revoked" | "token_expired" | "account_inactive" | "missing_scope"
            | "not_allowed_token_type" => TodoError::SignedOut(error.to_string()),
            e => TodoError::Failed(e.to_string()),
        }
    }
}

/// The Owner's To-do list at Slack.
#[async_trait]
pub trait TodoApi: Send + Sync {
    /// Adding answers with the To-do's ID, where Slack gives one.
    async fn call(&self, call: Call, item: Option<&Item>) -> Result<Option<String>, TodoError>;
    /// Something that changes when the Owner sets it up again (to report an ended token once).
    fn login_version(&self) -> String;
}

/// The list, reached with what is saved at the time: the user token, or else the earlier web sign-in.
pub struct Saved {
    dir: crate::state_dir::StateDir,
    /// The token (its [`version_of`]) found to be the Owner's.
    owners: Mutex<Option<String>>,
}

impl Saved {
    pub fn new(dir: &crate::state_dir::StateDir) -> Self {
        Self { dir: dir.clone(), owners: Mutex::new(None) }
    }

    /// Refuses a token that is another person's: what the Owner is asked would go into their list. The
    /// token is asked for before the bot has an Owner, so this is where the two are first known.
    async fn is_the_owners(&self, token: &UserToken) -> Result<(), TodoError> {
        let version = version_of(&token.0);
        if self.owners.lock().is_ok_and(|o| o.as_deref() == Some(version.as_str())) {
            return Ok(());
        }
        let whose = token.send("auth.test", &[]).await?;
        if whose["user_id"].as_str() != Some(crate::bridge::state::Access::load(&self.dir).owner.as_str()) {
            return Err(TodoError::SignedOut(NOT_THE_OWNERS.into()));
        }
        if let Ok(mut o) = self.owners.lock() {
            *o = Some(version);
        }
        Ok(())
    }
}

#[async_trait]
impl TodoApi for Saved {
    async fn call(&self, call: Call, item: Option<&Item>) -> Result<Option<String>, TodoError> {
        if let Some(token) = UserToken::saved(&self.dir) {
            self.is_the_owners(&token).await?;
            return token.call(call, item).await;
        }
        match WebSignIn::saved(&self.dir) {
            Some(web) => web.call(call, item).await,
            None => Err(TodoError::SignedOut("no user token saved".into())),
        }
    }

    fn login_version(&self) -> String {
        match UserToken::saved(&self.dir) {
            Some(token) => version_of(&token.0),
            None => std::fs::metadata(self.dir.join(LOGIN_FILE))
                .and_then(|m| m.modified())
                .map(|t| format!("{t:?}"))
                .unwrap_or_default(),
        }
    }
}

/// Tells one token from another without holding it.
fn version_of(token: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    token.hash(&mut h);
    format!("token {:016x}", h.finish())
}

/// The Owner's user token.
struct UserToken(String);

impl UserToken {
    fn saved(dir: &crate::state_dir::StateDir) -> Option<UserToken> {
        let env = dir.load_env().unwrap_or_default();
        env.into_iter().find(|(k, v)| k == TOKEN && !v.is_empty()).map(|(_, v)| UserToken(v))
    }

    async fn send(&self, method: &str, fields: &[(&str, &str)]) -> Result<serde_json::Value, TodoError> {
        let mut config = curl_line("header", &format!("Authorization: Bearer {}", self.0));
        if fields.is_empty() {
            config += &curl_line("data", "");
        }
        for (k, v) in fields {
            config += &curl_line("data-urlencode", &format!("{k}={v}"));
        }
        post(method, config).await
    }

    async fn call(&self, call: Call, item: Option<&Item>) -> Result<Option<String>, TodoError> {
        match (call, item) {
            (Call::Add, Some(i)) => {
                match self.send("todos.create", &[("channel_id", &i.channel), ("message_ts", &i.ts)]).await {
                    Ok(v) => Ok(v["todo"]["id"].as_str().map(str::to_string)),
                    // The Owner put it in themselves: it is in the list, which is what was asked
                    Err(TodoError::Failed(e)) if e == "already_saved" => Ok(None),
                    Err(e) => Err(e),
                }
            }
            (Call::Complete, Some(i)) => {
                let id = match i.id.is_empty() {
                    false => i.id.clone(),
                    // Added in the earlier way, or by the Owner: Slack gave no ID then
                    true => self.find(i).await?.ok_or_else(|| TodoError::Failed("todo_not_found".into()))?,
                };
                self.send("todos.update", &[("todo_id", &id), ("status", "completed")]).await.map(|_| None)
            }
            _ => self.send("todos.list", &[("limit", "1")]).await.map(|_| None),
        }
    }

    /// The ID of a message's To-do that is not completed yet.
    async fn find(&self, item: &Item) -> Result<Option<String>, TodoError> {
        for status in ["pending", "snoozed"] {
            let mut cursor = String::new();
            loop {
                let mut fields = vec![("status", status), ("limit", "50"), ("sort_by", "date_created"), ("sort_direction", "desc")];
                if !cursor.is_empty() {
                    fields.push(("cursor", &cursor));
                }
                let v = self.send("todos.list", &fields).await?;
                if let Some(id) = id_in(&v, item) {
                    return Ok(Some(id));
                }
                let next = v["response_metadata"]["next_cursor"].as_str().unwrap_or_default().to_string();
                if next.is_empty() || next == cursor {
                    break;
                }
                cursor = next;
            }
        }
        Ok(None)
    }
}

/// The ID of `item`'s To-do in one page of `todos.list`.
fn id_in(page: &serde_json::Value, item: &Item) -> Option<String> {
    let of = |t: &serde_json::Value, key: &str| t[key].as_str().unwrap_or_default().to_string();
    let todos = page["todos"].as_array()?;
    todos.iter().find(|t| of(t, "channel_id") == item.channel && of(t, "message_ts") == item.ts).map(|t| of(t, "id"))
}

/// The earlier way: the Owner's sign-in from their browser. **Only while no user token is saved.** That
/// sign-in can do anything the Owner can, so nothing but these three calls is ever made with it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WebSignIn {
    token: String,
    cookie: String,
}

impl WebSignIn {
    fn saved(dir: &crate::state_dir::StateDir) -> Option<WebSignIn> {
        serde_json::from_str(&std::fs::read_to_string(dir.join(LOGIN_FILE)).ok()?).ok()
    }

    fn method(call: Call) -> &'static str {
        match call {
            Call::Add => "saved.add",
            Call::Complete => "saved.update",
            Call::Check => "auth.test",
        }
    }

    /// The form fields, for the one message the call is about.
    fn fields(call: Call, item: Option<&Item>) -> Vec<(&'static str, String)> {
        let Some(i) = item else { return Vec::new() };
        let mut f = vec![("item_type", "message".to_string()), ("item_id", i.channel.clone()), ("ts", i.ts.clone())];
        match call {
            Call::Add => f.push(("todo_state", "to_do".into())),
            Call::Complete => {
                f.push(("mark", "completed".into()));
                f.push(("todo_state", "completed".into()));
            }
            Call::Check => {}
        }
        f
    }

    async fn call(&self, call: Call, item: Option<&Item>) -> Result<Option<String>, TodoError> {
        let mut config = curl_line("header", &format!("Cookie: d={}", self.cookie));
        config += &curl_line("form-string", &format!("token={}", self.token));
        for (k, v) in Self::fields(call, item) {
            config += &curl_line("form-string", &format!("{k}={v}"));
        }
        post(Self::method(call), config).await.map(|_| None)
    }
}

/// One call through `curl`, with the secrets handed over on its standard input (not on its command line,
/// which other users of the machine can read).
async fn post(method: &str, config: String) -> Result<serde_json::Value, TodoError> {
    let config = curl_line("url", &format!("https://slack.com/api/{method}")) + &config;
    let mut child = tokio::process::Command::new("curl")
        .args(["-sS", "--max-time", "20", "-K", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| TodoError::Failed(format!("curl did not start: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        stdin.write_all(config.as_bytes()).await.map_err(|e| TodoError::Failed(e.to_string()))?;
    }
    let out = child.wait_with_output().await.map_err(|e| TodoError::Failed(e.to_string()))?;
    if !out.status.success() {
        return Err(TodoError::Failed(format!("curl: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|_| TodoError::Failed("Slack's answer is not JSON".into()))?;
    match v["ok"].as_bool() {
        Some(true) => Ok(v),
        _ => Err(TodoError::from_slack(v["error"].as_str().unwrap_or("unknown"))),
    }
}

/// One line of a curl config: `name = "value"`, the value quoted the way curl reads it.
pub(crate) fn curl_line(name: &str, value: &str) -> String {
    let v = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("{name} = \"{v}\"\n")
}

/// One message this put into the To-do list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub channel: String,
    pub thread_ts: String,
    pub ts: String,
    /// The To-do's own ID at Slack. Empty: added in the earlier way, or already in the list.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
}

impl Item {
    pub fn new(channel: &str, thread_ts: &str, ts: &str) -> Self {
        Self { channel: channel.into(), thread_ts: thread_ts.into(), ts: ts.into(), id: String::new() }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Book {
    #[serde(default)]
    open: Vec<Item>,
    /// The token (its [`TodoApi::login_version`]) already reported as ended.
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
    api: Arc<dyn TodoApi>,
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
        api: Arc<dyn TodoApi>,
        chat: crate::chat::ChatRef,
        dir: crate::state_dir::StateDir,
    ) -> Self {
        let book = serde_json::from_value(dir.read_json_or(BOOK_FILE, serde_json::json!({}))).unwrap_or_default();
        Self { channels: Some(channels), api, chat, dir, book: Mutex::new(book), added: Mutex::new(VecDeque::new()) }
    }

    /// Follows the settings of `dir`, whatever they are at the time.
    pub fn following(dir: crate::state_dir::StateDir, api: Arc<dyn TodoApi>, chat: crate::chat::ChatRef) -> Self {
        Self { channels: None, ..Self::new(Vec::new(), api, chat, dir) }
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
        match self.api.call(Call::Add, Some(&item)).await {
            Ok(id) => {
                ctx.info("bridge", &format!("owner_todo added for {}", item.ts));
                if let Ok(mut b) = self.book.lock() {
                    if !b.open.iter().any(|i| i.channel == item.channel && i.ts == item.ts) {
                        b.open.push(Item { id: id.unwrap_or_default(), ..item.clone() });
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
            match self.api.call(Call::Complete, Some(&item)).await {
                Ok(_) => {
                    ctx.info("bridge", &format!("owner_todo completed for {}", item.ts));
                    self.forget(&item);
                }
                // The Owner removed it themselves, or the message is gone: nothing left to complete
                Err(TodoError::Failed(e)) if matches!(e.as_str(), "not_found" | "item_not_found" | "message_not_found" | "todo_not_found") => {
                    ctx.info("bridge", &format!("owner_todo for {} was gone already ({e})", item.ts));
                    self.forget(&item);
                }
                Err(e) => {
                    let _ = self.failed(&item.channel, &ctx, "complete", e).await;
                }
            }
        }
    }

    /// The daily look at whether the list can still be reached.
    pub async fn check(&self) {
        // On everywhere: no channel is the one to say it in, so the Owner is told directly
        let owner = || crate::bridge::state::Access::load(&self.dir).owner;
        let Some(channel) = self.channels().first().map(|c| if c == ALL { owner() } else { c.clone() }) else { return };
        let ctx = LogCtx::default();
        match self.api.call(Call::Check, None).await {
            Ok(_) => ctx.info("bridge", "owner_todo checked: the To-do list can be reached"),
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

    /// Log a failed call; when the token has ended, tell the channel once per sign-in. Returns what
    /// to tell the agent.
    async fn failed(&self, channel: &str, ctx: &LogCtx, what: &str, e: TodoError) -> String {
        match e {
            TodoError::Failed(e) => {
                ctx.error("bridge", &format!("owner_todo {what} failed: {e}"));
                format!("the To-do could not be changed: {e}")
            }
            TodoError::SignedOut(e) => {
                ctx.error("bridge", &format!("owner_todo {what}: the Owner's token no longer works ({e})"));
                let version = self.api.login_version();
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
                    // For the Owner, so in the language they last wrote in
                    let owner = crate::bridge::state::Access::load(&self.dir).owner;
                    let text = crate::i18n::with(crate::bridge::thread_lang::person(&owner), || signed_out_notice(&e));
                    if let Err(e) = self.chat.post_message(channel, &text, None).await {
                        ctx.error("bridge", &format!("owner_todo: the notice about the token did not post: {e}"));
                    }
                }
                "the To-do could not be added: the Owner's Slack token for To-dos no longer works".into()
            }
        }
    }
}

/// The notice when the Owner's token no longer works (posted once per token, in the channel).
pub fn signed_out_notice(why: &str) -> String {
    let command = crate::cli::command("todos");
    if why == NOT_THE_OWNERS {
        return crate::t!(
            "What needs you does not go into your Slack To-do list: the user token saved for it belongs to someone else. Everything else keeps working. Run `{command}` on the gateway and paste your own token. To stop using it, run `{command} off`.",
            "Slack の To-do に用件が入りません。そのために保存したユーザーのトークンが、ほかの人の物だからです。ほかの機能はそのまま動いています。ゲートウェイで `{command}` を実行して、自分のトークンを貼ってください。やめるには `{command} off` を実行します。"
        );
    }
    crate::t!(
        "Your Slack To-do list no longer gets what needs you: the user token agentgw used for it doesn't work any more. Everything else keeps working. To set it up again, run `{command}` on the gateway. To stop using it, run `{command} off`.",
        "Slack の To-do に用件が入らなくなりました。そのために使っていたユーザーのトークンが使えなくなったためです。ほかの機能はそのまま動いています。もう一度設定するには、ゲートウェイで `{command}` を実行してください。やめるには `{command} off` を実行します。"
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
    pub struct FakeApi {
        pub calls: Mutex<Vec<(Call, Option<Item>)>>,
        pub answer: Mutex<Option<TodoError>>,
        pub version: Mutex<String>,
    }

    #[async_trait]
    impl TodoApi for FakeApi {
        async fn call(&self, call: Call, item: Option<&Item>) -> Result<Option<String>, TodoError> {
            self.calls.lock().unwrap().push((call, item.cloned()));
            match self.answer.lock().unwrap().clone() {
                Some(e) => Err(e),
                None => Ok(None),
            }
        }
        fn login_version(&self) -> String {
            self.version.lock().unwrap().clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeApi;
    use super::*;
    use crate::chat::fake::FakeChat;

    fn item(thread: &str, ts: &str) -> Item {
        Item::new("C_COS", thread, ts)
    }

    fn setup() -> (OwnerTodos, Arc<FakeApi>, Arc<FakeChat>, tempdir_lite::Dir) {
        let tmp = tempdir_lite::Dir::new();
        let api = Arc::new(FakeApi::default());
        let chat = Arc::new(FakeChat::default());
        let t = OwnerTodos::new(
            vec!["C_COS".into()],
            api.clone(),
            chat.clone(),
            crate::state_dir::StateDir::at(tmp.path().to_path_buf()),
        );
        (t, api, chat, tmp)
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

    /// The web sign-in can do anything the Owner can: only these calls are made with it, and the ones that
    /// act on the whole list are not named here (built from pieces, so this test does not name them either).
    #[test]
    fn little_is_done_with_a_web_sign_in() {
        assert_eq!([Call::Add, Call::Complete, Call::Check].map(WebSignIn::method), ["saved.add", "saved.update", "auth.test"]);
        let source = include_str!("owner_todos.rs");
        for word in ["markCompleted", "clearCompleted", "bulkUpdate", "bulkDelete"] {
            let call = format!("saved.{word}");
            assert!(!source.contains(&call), "{call} must not appear in the code");
        }
    }

    #[test]
    fn a_to_do_is_found_by_its_message() {
        let page = serde_json::json!({"ok": true, "todos": [
            {"id": "a", "source_type": "manual", "title": "mine"},
            {"id": "b", "channel_id": "C_OTHER", "message_ts": "2.0"},
            {"id": "c", "channel_id": "C_COS", "message_ts": "2.0"},
        ]});
        assert_eq!(id_in(&page, &item("1.0", "2.0")).as_deref(), Some("c"));
        assert_eq!(id_in(&page, &item("1.0", "3.0")), None);
    }

    /// Items recorded before there were IDs are still read, and the ID is kept once there is one.
    #[test]
    fn the_record_of_the_earlier_way_is_read() {
        let old: Book = serde_json::from_str(r#"{"open":[{"channel":"C_COS","thread_ts":"1.0","ts":"2.0"}]}"#).unwrap();
        assert_eq!(old.open, [item("1.0", "2.0")]);
        let new = serde_json::to_string(&Item { id: "x".into(), ..item("1.0", "2.0") }).unwrap();
        assert_eq!(serde_json::from_str::<Item>(&new).unwrap().id, "x");
    }

    /// The web sign-in is used only while there is no user token.
    #[test]
    fn a_user_token_replaces_the_web_sign_in() {
        let tmp = tempdir_lite::Dir::new();
        let dir = crate::state_dir::StateDir::at(tmp.path().to_path_buf());
        dir.write_atomic(LOGIN_FILE, r#"{"token":"xoxc-1","cookie":"xoxd-1"}"#).unwrap();
        dir.write_atomic(".env", "SLACK_USER_TOKEN=\n").unwrap();
        assert!(UserToken::saved(&dir).is_none() && WebSignIn::saved(&dir).is_some());
        let before = Saved::new(&dir).login_version();
        dir.write_atomic(".env", "SLACK_USER_TOKEN=xoxp-1\n").unwrap();
        assert_eq!(UserToken::saved(&dir).unwrap().0, "xoxp-1");
        let after = Saved::new(&dir).login_version();
        assert!(before != after && !after.contains("xoxp"), "{after}");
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
        let (api, chat) = (Arc::new(FakeApi::default()), Arc::new(FakeChat::default()));
        let t = OwnerTodos::following(dir.clone(), api.clone(), chat.clone());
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
        *api.answer.lock().unwrap() = Some(TodoError::SignedOut("invalid_auth".into()));
        t.check().await;
        assert!(chat.calls()[0].starts_with("post U1 - ") && chat.calls()[0].contains("agentgw todos"), "{:?}", chat.calls());
        on("off");
        t.check().await;
        assert_eq!(chat.calls().len(), 1);
    }

    #[test]
    fn the_fields_name_one_message() {
        let i = item("1.0", "2.0");
        let add = WebSignIn::fields(Call::Add, Some(&i));
        assert!(add.contains(&("item_type", "message".into())));
        assert!(add.contains(&("item_id", "C_COS".into())));
        assert!(add.contains(&("ts", "2.0".into())));
        assert!(add.contains(&("todo_state", "to_do".into())));
        assert!(!add.iter().any(|(k, _)| *k == "date_due"), "no due date");
        let done = WebSignIn::fields(Call::Complete, Some(&i));
        assert!(done.contains(&("mark", "completed".into())));
        assert!(WebSignIn::fields(Call::Check, None).is_empty());
    }

    #[tokio::test]
    async fn added_then_completed_when_the_owner_writes_after_it() {
        let (t, api, _chat, _tmp) = setup();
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
        let calls: Vec<Call> = api.calls.lock().unwrap().iter().map(|(c, _)| *c).collect();
        assert_eq!(calls, [Call::Add, Call::Complete]);
    }

    #[tokio::test]
    async fn a_new_one_in_the_same_thread_completes_the_older_ones() {
        let (t, api, _chat, _tmp) = setup();
        t.add(item("1.0", "2.0"), 0).await.unwrap();
        t.add(item("9.0", "2.5"), 0).await.unwrap();
        t.add(item("1.0", "3.0"), 0).await.unwrap();
        // The other thread keeps its own
        assert_eq!(t.open_items(), vec![item("9.0", "2.5"), item("1.0", "3.0")]);
        let calls = api.calls.lock().unwrap().clone();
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
        let (t, api, _chat, _tmp) = setup();
        t.add(item("1.0", "2.0"), 0).await.unwrap();
        *api.answer.lock().unwrap() = Some(TodoError::Failed("ratelimited".into()));
        assert!(t.add(item("1.0", "3.0"), 0).await.is_err());
        assert_eq!(t.open_items(), vec![item("1.0", "2.0")]);
        let calls: Vec<Call> = api.calls.lock().unwrap().iter().map(|(c, _)| *c).collect();
        assert_eq!(calls, [Call::Add, Call::Add]);
    }

    #[tokio::test]
    async fn only_what_it_added_is_completed() {
        // A To-do in the thread that agentgw did not add (the Owner's own) is not in the record: not touched
        let (t, api, _chat, _tmp) = setup();
        t.add(item("1.0", "3.0"), 0).await.unwrap();
        let calls = api.calls.lock().unwrap().clone();
        assert_eq!(calls, [(Call::Add, Some(item("1.0", "3.0")))]);
    }

    #[tokio::test]
    async fn completed_when_the_thread_ends() {
        let (t, _api, _chat, _tmp) = setup();
        t.add(item("1.0", "2.0"), 0).await.unwrap();
        t.add(item("1.0", "4.0"), 0).await.unwrap();
        t.thread_ended("C_COS", "1.0").await;
        assert!(t.open_items().is_empty());
    }

    #[tokio::test]
    async fn other_channels_are_left_alone() {
        let (t, api, _chat, _tmp) = setup();
        let other = Item::new("C_OTHER", "1.0", "2.0");
        assert!(t.add(other, 0).await.is_err());
        assert!(api.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_record_survives_a_restart() {
        let (t, _api, _chat, tmp) = setup();
        t.add(item("1.0", "2.0"), 0).await.unwrap();
        let again = OwnerTodos::new(
            vec!["C_COS".into()],
            Arc::new(FakeApi::default()),
            Arc::new(FakeChat::default()),
            crate::state_dir::StateDir::at(tmp.path().to_path_buf()),
        );
        assert_eq!(again.open_items(), vec![item("1.0", "2.0")]);
    }

    #[tokio::test]
    async fn an_hourly_limit() {
        let (t, _api, _chat, _tmp) = setup();
        for n in 0..MAX_PER_HOUR {
            t.add(item("1.0", &format!("{}.0", n + 2)), 1000).await.unwrap();
        }
        assert!(t.add(item("1.0", "99.0"), 2000).await.is_err());
        // An hour on, it adds again
        assert!(t.add(item("1.0", "99.0"), 3_700_000).await.is_ok());
    }

    /// When the sign-in has ended, the channel is told once — not again for the same sign-in, and
    /// again after the Owner signs in anew and that one ends too.
    #[tokio::test]
    async fn an_ended_sign_in_is_told_once() {
        let (t, api, chat, _tmp) = setup();
        *api.answer.lock().unwrap() = Some(TodoError::SignedOut("invalid_auth".into()));
        *api.version.lock().unwrap() = "v1".into();
        assert!(t.add(item("1.0", "2.0"), 0).await.is_err());
        t.check().await;
        let posts = chat.calls();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].starts_with("post C_COS - "), "{posts:?}");
        assert!(posts[0].contains("agentgw todos"), "{posts:?}");
        *api.version.lock().unwrap() = "v2".into();
        t.check().await;
        assert_eq!(chat.calls().len(), 2);
    }

    #[test]
    fn slack_errors_that_mean_signed_out() {
        assert_eq!(TodoError::from_slack("invalid_auth"), TodoError::SignedOut("invalid_auth".into()));
        assert_eq!(TodoError::from_slack("token_revoked"), TodoError::SignedOut("token_revoked".into()));
        assert_eq!(TodoError::from_slack("missing_scope"), TodoError::SignedOut("missing_scope".into()));
        assert_eq!(TodoError::from_slack("ratelimited"), TodoError::Failed("ratelimited".into()));
    }

    #[test]
    fn curl_config_quotes_values() {
        assert_eq!(curl_line("form-string", "a\"b\\c"), "form-string = \"a\\\"b\\\\c\"\n");
    }
}
