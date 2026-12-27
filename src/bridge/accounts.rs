//! The Claude Code account each conversation runs on, on this machine.
//!
//! The gateway keeps which account each channel chose (`gateway::accounts`); this side reads that
//! every two minutes, maps a name to this machine's folder (`crate::accounts`) and decides, when a
//! conversation starts, what it runs with:
//!
//! - the chosen account, signed in → its folder
//! - an account this machine does not have (a Lead's choice reaching a repo channel here) → `default`,
//!   and the thread is told once
//! - an account that is here but signed out → **nothing runs**: accounts are kept apart on purpose,
//!   so a request is not quietly run as someone else
//!
//! A conversation is woken again on the account it started on (`ThreadEntry::account`).

use crate::accounts::{self, Choice};
use crate::bridge::{Bridge, ProbeDone};
use crate::agent::SessionId;
use crate::chat::ThreadKey;
use crate::log::LogCtx;
use std::collections::{HashMap, HashSet};

/// How often the gateway's choices are read again.
const READ_EVERY_MS: u64 = 2 * 60_000;

/// The channels told that their account is missing here (`{"<channel>": ["<account>"]}`). A file,
/// so that a restart does not tell them again.
const MISSING_TOLD_FILE: &str = "account-missing-told.json";

#[derive(Default)]
pub struct AccountState {
    /// Where to ask the gateway. `None` = a Bridge on its own: every channel uses `default`.
    pub ask: Option<crate::bridge::machine::GatewayAsk>,
    /// The gateway's last answer: channel → `{"name", "from", "from_name", "channel_name", "machine"}`.
    pub map: serde_json::Map<String, serde_json::Value>,
    pub read_at_ms: u64,
    /// Accounts the sign-in watch found signed out (a credentials file can outlive its sign-in).
    pub signed_out: HashSet<String>,
    /// The config folder each warm pool agent was started with. A pool agent is only handed to a
    /// conversation that would run on the same one.
    pub pool_dirs: HashMap<String, Option<String>>,
    /// Each account's email as `claude auth status` last said it.
    pub emails: HashMap<String, String>,
    /// Each account's usage as last measured: (the rows in words, when).
    pub usage: HashMap<String, (String, u64)>,
    /// When each account other than `default` comes back from its usage limit (`default`'s is
    /// `Bridge::limited_until_ms`).
    pub limits: HashMap<String, u64>,
    /// Requests kept while their account is at its limit (`limits.rs`).
    pub held: Vec<crate::bridge::limits::Held>,
    pub held_loaded: bool,
    /// The kept request being handed to Claude now: let through the duplicate check once.
    pub releasing: Option<String>,
    /// (account, reset) pairs the Owner was told about.
    pub dm_told: HashSet<(String, u64)>,
    /// When each account's usage was last measured.
    pub usage_polled: HashMap<String, u64>,
    pub sign_in_checked_at: u64,
    /// Conversations to stop because their channel switched account, once they are quiet: their
    /// thread then carries on on the new account with the next message (`account <name>`).
    pub switching: Vec<ThreadKey>,
    /// The messages handed to a conversation in [`Self::switching`] (still on its old account):
    /// kept so that, if that account is at its limit, they can be handed again on the new one.
    pub switch_sent: HashMap<ThreadKey, Vec<crate::chat::InboundMsg>>,
    /// When a conversation started on another account is copied to the one signed in now without
    /// asking (the gateway's `account-change`, read with its choices).
    pub copy_mode: accounts::CopyMode,
    /// What the Owner allowed for `ask-once`: channel → accounts copied to.
    pub copy_ok: HashMap<String, HashSet<String>>,
    /// How many times each window's account screen was answered without asking — a cap, so a
    /// screen that does not move on is not pressed for ever.
    pub copy_pressed: HashMap<String, u32>,
    /// Threads whose account screen the Owner answered with "copy and continue" on the gateway's
    /// notice, until when (epoch ms): the confirmation that follows is pressed for them, so one
    /// press copies and continues, as the notice says. **By thread, not window**: a prompt taken
    /// back after a restart names the window one way and the screen watch another, and the mark
    /// was missed (2026-12-11).
    pub owner_copy: HashMap<String, u64>,
}

impl Bridge {
    /// Reads the gateway's choices again, every [`READ_EVERY_MS`], off the loop.
    pub(super) fn accounts_kick(&mut self) {
        let Some(ask) = self.accounts.ask.clone() else { return };
        let now = self.deps.clock.now_ms();
        if self.accounts.read_at_ms != 0 && now.saturating_sub(self.accounts.read_at_ms) < READ_EVERY_MS {
            return;
        }
        self.accounts.read_at_ms = now;
        let tx = self.probe_tx.clone();
        tokio::spawn(async move {
            let out = ask.ask(|req_id| crate::bridge::gateway::link::LinkFrame::ReadAccounts { req_id }).await;
            let _ = tx.send(ProbeDone::Accounts(out)).await;
        });
    }

    /// Reads them now (after `account <name>` changed one).
    pub(super) fn accounts_read_now(&mut self) {
        self.accounts.read_at_ms = 0;
        self.accounts_kick();
    }

    pub(super) fn on_accounts_read(&mut self, out: Result<serde_json::Value, String>) {
        match out {
            Ok(v) => {
                let map = v["channels"].as_object().cloned().unwrap_or_default();
                if map != self.accounts.map {
                    LogCtx::default().info(
                        "bridge",
                        &format!(
                            "accounts: {}",
                            if map.is_empty() {
                                "every channel uses default".to_string()
                            } else {
                                map.iter().map(|(c, v)| format!("{c}={}", v["name"].as_str().unwrap_or("?"))).collect::<Vec<_>>().join(" ")
                            }
                        ),
                    );
                }
                self.accounts.map = map;
                let mode = accounts::CopyMode::of(v["copy"].as_str());
                let ok = accounts::copy_allowed(&v["copy_ok"]);
                if mode != self.accounts.copy_mode || ok != self.accounts.copy_ok {
                    LogCtx::default().info("bridge", &format!("accounts: account-change {} (allowed: {ok:?})", mode.as_str()));
                }
                self.accounts.copy_mode = mode;
                self.accounts.copy_ok = ok;
            }
            Err(e) => LogCtx::default().info("bridge", &format!("accounts: could not read the choices from the gateway: {e}")),
        }
    }

    /// The copying setting in effect and what the Owner allowed. A Bridge on its own reads its own
    /// file; one with a gateway, the gateway's (read with the account choices).
    pub(super) fn copy_policy(&self) -> (accounts::CopyMode, HashMap<String, HashSet<String>>) {
        if self.accounts.ask.is_some() {
            return (self.accounts.copy_mode, self.accounts.copy_ok.clone());
        }
        let v = self.deps.dir.read_json_or(accounts::COPY_FILE, serde_json::json!({}));
        (accounts::CopyMode::of(v["mode"].as_str()), accounts::copy_allowed(&v["allowed"]))
    }

    /// The Owner allowed copying conversations in `channel` to `target`: known here at once, and
    /// written down where the setting lives (the gateway, or this state directory on its own).
    pub(super) fn allow_copy(&mut self, channel: &str, target: &str) {
        self.accounts.copy_ok.entry(channel.to_string()).or_default().insert(target.to_string());
        let ctx = LogCtx::default();
        ctx.info("bridge", &format!("account copy: the Owner allowed copying in {channel} to {target}"));
        match self.accounts.ask.clone() {
            Some(ask) => {
                let (channel, target) = (channel.to_string(), target.to_string());
                tokio::spawn(async move {
                    let out = ask
                        .ask(|req_id| crate::bridge::gateway::link::LinkFrame::AllowCopy { req_id, channel: channel.clone(), target })
                        .await;
                    if let Err(e) = out {
                        LogCtx::default().error("bridge", &format!("account copy: could not record {channel} at the gateway: {e}"));
                    }
                });
            }
            None => {
                let mut v = self.deps.dir.read_json_or(accounts::COPY_FILE, serde_json::json!({}));
                if !v["allowed"].is_object() {
                    v["allowed"] = serde_json::json!({});
                }
                if !v["allowed"][channel].is_object() {
                    v["allowed"][channel] = serde_json::json!({});
                }
                v["allowed"][channel][target] = crate::clock::iso8601(self.deps.clock.now_ms()).into();
                if let Err(e) = self.deps.dir.write_json_atomic(accounts::COPY_FILE, &v) {
                    ctx.error("bridge", &format!("account copy: {}: {e}", accounts::COPY_FILE));
                }
            }
        }
    }

    /// `account-change`: show the setting, or change it.
    pub(super) async fn account_copy(&mut self, channel: &str, root_ts: &str, mode: Option<accounts::CopyMode>) {
        let key = ThreadKey::new(channel, root_ts);
        let Some(mode) = mode else {
            if let Some(ask) = self.accounts.ask.clone() {
                // Read now, not the copy from up to two minutes ago
                if let Ok(v) = ask.ask(|req_id| crate::bridge::gateway::link::LinkFrame::ReadAccounts { req_id }).await {
                    self.on_accounts_read(Ok(v));
                }
            }
            let (mode, allowed) = self.copy_policy();
            let text = account_copy_text(mode, allowed.get(channel));
            self.post(channel, root_ts, text, &key);
            return;
        };
        let out = match self.accounts.ask.clone() {
            Some(ask) => {
                let m = mode.as_str().to_string();
                ask.ask(|req_id| crate::bridge::gateway::link::LinkFrame::SetCopyMode { req_id, mode: m }).await.map(|_| ())
            }
            None => {
                let mut v = self.deps.dir.read_json_or(accounts::COPY_FILE, serde_json::json!({}));
                if !v.is_object() {
                    v = serde_json::json!({});
                }
                v["mode"] = mode.as_str().into();
                self.deps.dir.write_json_atomic(accounts::COPY_FILE, &v).map_err(|e| e.to_string())
            }
        };
        let text = match out {
            Ok(()) => {
                self.accounts.copy_mode = mode;
                LogCtx::default().info("bridge", &format!("account-change: now {}", mode.as_str()));
                account_copy_changed_text(mode)
            }
            Err(e) => {
                LogCtx::default().error("bridge", &format!("account-change: could not change it: {e}"));
                crate::t!(
                    "Couldn't change the setting (the gateway didn't answer, or it couldn't be saved). Send it again in a moment.",
                    "設定を変えられませんでした(ゲートウェイが答えなかったか、記録に書けませんでした)。少し待ってから、もう一度送ってください。"
                )
            }
        };
        self.post(channel, root_ts, text, &key);
    }

    /// The account `channel` chose (its own, or its Lead's), `default` if none.
    pub(super) fn channel_account(&self, channel: &str) -> String {
        self.accounts.map.get(channel).and_then(|v| v["name"].as_str()).unwrap_or(accounts::DEFAULT).to_string()
    }

    /// The Lead's channel name when `channel`'s choice came from its Lead.
    pub(super) fn channel_account_from(&self, channel: &str) -> Option<String> {
        self.accounts.map.get(channel).and_then(|v| v["from_name"].as_str()).filter(|n| !n.is_empty()).map(str::to_string)
    }

    pub(super) fn account_choice(&self, name: &str) -> Choice {
        let out = &self.accounts.signed_out;
        accounts::choose(self.deps.dir.path(), &self.access.owner, name, &|n| out.contains(n))
    }

    /// The config folder a conversation on `name` runs with (`None` = agentgw's own). `Err` names
    /// the account that is signed out.
    pub(super) fn account_dir(&self, name: &str) -> Result<Option<String>, String> {
        let out = &self.accounts.signed_out;
        accounts::config_dir(self.deps.dir.path(), &self.access.owner, name, &|n| out.contains(n))
            .map(|d| d.map(|d| d.to_string_lossy().into_owned()))
    }

    /// What a **new** conversation in `channel` runs on: (the account it is recorded under, its
    /// config folder). Tells the thread once when the chosen account is missing here. `Err` is the
    /// text to answer with when it cannot run.
    pub(super) fn new_conversation_account(&mut self, key: &ThreadKey, channel: &str) -> Result<(String, Option<String>), String> {
        let name = self.channel_account(channel);
        let choice = self.account_choice(&name);
        if let Choice::Folder(dir) = &choice {
            accounts::was_signed_in(dir); // also one signed in outside `login`
        }
        if choice == Choice::Missing {
            if let (ch, Some(ts)) = key.split()
                && self.first_time_missing(channel, &name)
            {
                let machine = self.machine_name.clone();
                self.post(&ch, &ts, missing_notice(&name, &machine), key);
            }
            LogCtx::default().info("bridge", &format!("accounts: {channel} chose {name}, which this machine does not have — using default"));
            return self.account_dir(accounts::DEFAULT).map(|d| (accounts::DEFAULT.to_string(), d)).map_err(|n| signed_out_notice(&n));
        }
        self.account_dir(&name).map(|d| (name, d)).map_err(|n| signed_out_notice(&n))
    }

    /// Whether `channel` has not been told yet that `name` is missing here; it counts as told from now.
    pub(super) fn first_time_missing(&self, channel: &str, name: &str) -> bool {
        let mut told = self.deps.dir.read_json_or(MISSING_TOLD_FILE, serde_json::json!({}));
        if !told.is_object() {
            told = serde_json::json!({});
        }
        let mut names: Vec<String> = serde_json::from_value(told[channel].clone()).unwrap_or_default();
        if names.iter().any(|n| n == name) {
            return false;
        }
        names.push(name.to_string());
        told[channel] = names.into();
        self.write_missing_told(&told);
        true
    }

    /// `name` is signed in here now: should it go missing again, that is news again.
    fn forget_missing_told(&self, name: &str) {
        let mut told = self.deps.dir.read_json_or(MISSING_TOLD_FILE, serde_json::json!({}));
        let before = told.clone();
        for names in told.as_object_mut().into_iter().flat_map(|m| m.values_mut()).filter_map(|v| v.as_array_mut()) {
            names.retain(|n| n != name);
        }
        if told != before {
            self.write_missing_told(&told);
        }
    }

    fn write_missing_told(&self, told: &serde_json::Value) {
        if let Err(e) = self.deps.dir.write_json_atomic(MISSING_TOLD_FILE, told) {
            LogCtx::default().error("bridge", &format!("accounts: could not write {MISSING_TOLD_FILE}: {e}"));
        }
    }

    /// What the conversation of thread `root_ts` is woken on: the account it started on.
    pub(super) fn thread_account(&self, root_ts: &str) -> Result<(String, Option<String>), String> {
        let name = self.threads.get(root_ts).and_then(|e| e.account.clone()).unwrap_or_else(|| accounts::DEFAULT.to_string());
        self.account_dir(&name).map(|d| (name, d)).map_err(|n| signed_out_notice(&n))
    }

    /// The account thread `root_ts`'s conversation **really runs on** now: the one whose config
    /// folder its process has (read from the process where it can be, else the folder it was
    /// started with). Not the thread's record alone: switching the channel rewrites the record at
    /// once, while the running conversation stays on the old account until it is stopped. Falls
    /// back to the record when no account has that folder.
    pub(super) fn running_account(&self, root_ts: &str) -> String {
        let Some(e) = self.threads.get(root_ts) else { return accounts::DEFAULT.to_string() };
        let recorded = e.account.clone().unwrap_or_else(|| accounts::DEFAULT.to_string());
        let mut has = e.config_dir.clone();
        if let Some(sid) = e.agent_id.as_deref() {
            let name = SessionId::from(sid.to_string()).window_name();
            if let Some(pid) = self.deps.agent.pid_of(self.workers.window_of(sid).as_deref(), &name)
                && let Some(real) = self.deps.agent.config_dir_of(pid)
            {
                has = real;
            }
        }
        if self.account_dir(&recorded).ok().as_ref() == Some(&has) {
            return recorded;
        }
        let mut names = accounts::names(self.deps.dir.path(), &self.access.owner);
        if !names.iter().any(|n| n == accounts::DEFAULT) {
            names.insert(0, accounts::DEFAULT.to_string());
        }
        names.into_iter().find(|n| self.account_dir(n).ok().as_ref() == Some(&has)).unwrap_or(recorded)
    }

    /// Whether thread `key`'s conversation (one in [`AccountState::switching`]) is still running on
    /// the account its channel switched away from, and that account is at its limit: it can do
    /// nothing more there, so it is stopped at once and its requests go to the new account.
    pub(super) fn switched_off_a_limit(&self, key: &ThreadKey) -> bool {
        let root = key.split().1.unwrap_or_default();
        let running = self.running_account(&root);
        let recorded = self.threads.get(&root).and_then(|e| e.account.clone()).unwrap_or_else(|| accounts::DEFAULT.to_string());
        running != recorded && self.limit_of(&running) > self.deps.clock.now_ms()
    }

    /// Writes down the account thread `root_ts`'s conversation started on (`default` is left
    /// unwritten, as threads from before accounts are).
    pub(super) fn record_thread_account(&mut self, root_ts: &str, name: Option<&str>) {
        let Some(e) = self.threads.entries.get_mut(root_ts) else { return };
        let name = name.filter(|n| *n != accounts::DEFAULT).map(str::to_string);
        if e.account == name {
            return;
        }
        e.account = name;
        if let Err(err) = self.threads.save() {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {err}"));
        }
    }

    /// Writes down the config folder thread `root_ts`'s conversation was just started with.
    pub(super) fn record_thread_dir(&mut self, root_ts: &str, dir: Option<String>) {
        let Some(e) = self.threads.entries.get_mut(root_ts) else { return };
        if e.config_dir == dir {
            return;
        }
        e.config_dir = dir;
        if let Err(err) = self.threads.save() {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {err}"));
        }
    }

    /// Whether conversation `sid` has a process running. **Not `window_of` alone**: a conversation
    /// that outlived a Bridge restart has no window id until its next hook, and is found by its
    /// window name.
    pub(super) fn conversation_alive(&self, sid: &str) -> bool {
        let name = SessionId::from(sid.to_string()).window_name();
        self.deps.agent.pid_of(self.workers.window_of(sid).as_deref(), &name).is_some()
    }

    /// Queues for a restart every running conversation whose config folder is not the one its
    /// account uses now: its channel chose another account, or the account's folder changed (the
    /// first `login` to `default` moves it from `~/.claude` to its own). Compared by folder, not
    /// by name. Only `channel`'s threads, or only those on `account`, when given. Returns how many were
    /// queued. An account that is signed out is left alone.
    pub(super) fn queue_moved_conversations(&mut self, only_channel: Option<&str>, only_account: Option<&str>) -> usize {
        let candidates: Vec<(String, String, String, Option<String>, String)> = self
            .threads
            .entries
            .iter()
            .filter(|(_, e)| only_channel.is_none_or(|c| e.channel_id.as_deref() == Some(c)))
            .filter_map(|(ts, e)| {
                Some((
                    ts.clone(),
                    e.channel_id.clone()?,
                    e.agent_id.clone()?,
                    e.config_dir.clone(),
                    e.account.clone().unwrap_or_else(|| accounts::DEFAULT.to_string()),
                ))
            })
            .collect();
        let mut queued = 0;
        // **One window list, not one tmux call per record.** Most records are conversations long over
        // (1,329 on a real gateway, a dozen running): asking tmux for each one's process cost 3.8s of
        // every start-up. Only a conversation with a window has a process to ask about
        let live = self.live_windows();
        for (root, channel, sid, has, account) in candidates {
            if only_account.is_some_and(|a| a != account) || !live.contains_key(&sid) {
                continue;
            }
            let Ok(wants) = self.account_dir(&account) else { continue };
            let name = SessionId::from(sid.clone()).window_name();
            let Some(pid) = self.deps.agent.pid_of(self.workers.window_of(&sid).as_deref(), &name) else { continue };
            // The folder the process really has, where it can be read; else the one it was started with
            let has = self.deps.agent.config_dir_of(pid).unwrap_or(has);
            if wants == has {
                continue;
            }
            let key = ThreadKey::new(&channel, &root);
            LogCtx { session_id: Some(sid.clone()), thread_key: Some(key.clone()) }.info(
                "bridge",
                &format!("account: {key} runs on {} but {account} uses {} — restarting it once it is quiet", has.as_deref().unwrap_or("~/.claude"), wants.as_deref().unwrap_or("~/.claude")),
            );
            queued += 1;
            if !self.accounts.switching.contains(&key) {
                self.accounts.switching.push(key);
            }
        }
        queued
    }

    /// The config folder warm pool agents start with: `default`'s. `Err` = `default` is signed out
    /// (no pool agents then).
    pub(super) fn pool_config_dir(&self) -> Result<Option<String>, String> {
        self.account_dir(accounts::DEFAULT)
    }

    /// Whether warm pool agent `sid` runs on `dir`.
    pub(super) fn pool_runs_on(&self, sid: &str, dir: &Option<String>) -> bool {
        &self.pool_dir(sid) == dir
    }

    /// The folder pool agent `sid` runs with: read from its process where possible (one that
    /// outlived a restart has no other record), else the one it was started with.
    fn pool_dir(&self, sid: &str) -> Option<String> {
        let name = SessionId::from(sid.to_string()).window_name();
        self.deps
            .agent
            .pid_of(self.workers.window_of(sid).as_deref(), &name)
            .and_then(|pid| self.deps.agent.config_dir_of(pid))
            .unwrap_or_else(|| self.accounts.pool_dirs.get(sid).cloned().flatten())
    }

    /// Closes the pool agents not on `default`'s folder (it moved with a first sign-in, or they
    /// outlived a restart from before): never claimed, they would only sit there. They hold no
    /// conversation; the next refill starts them again on the right folder.
    pub(super) async fn retire_moved_pools(&mut self) {
        let Ok(wants) = self.pool_config_dir() else { return };
        let moved: Vec<(String, String)> = self
            .workers
            .pool_rows()
            .into_iter()
            .map(|(_, sid, _, _)| sid)
            .filter(|sid| self.pool_dir(sid) != wants)
            .map(|sid| (SessionId::from(sid.clone()).window_name(), sid))
            .collect();
        for (name, sid) in moved {
            let ctx = LogCtx { session_id: Some(sid.clone()), thread_key: None };
            let window_id = self.workers.window_of(&sid);
            if let Some(pid) = self.deps.agent.pid_of(window_id.as_deref(), &name) {
                pid.kill_graceful(crate::agent::KILL_GRACE_MS).await;
            }
            let _ = self.deps.agent.terminate(&crate::agent::Window::of(window_id.as_deref().unwrap_or(&name)));
            self.drop_pool_worker(&sid, &format!("is not on default's folder ({})", wants.as_deref().unwrap_or("~/.claude")), &ctx);
            self.workers.forget(&sid);
        }
    }
}

/// The thread is told: the account its channel chose is signed out, so nothing ran.
pub fn signed_out_notice(name: &str) -> String {
    crate::t!(
        "The sign-in of `{name}` has expired, so this request can't run. Send `login {name}`, then send it again.",
        "`{name}` のサインインが切れているので、この依頼は動かせません。 `login {name}` と送ってから、もう一度送ってください。"
    )
}

/// The thread is told once: the account its channel chose is not signed in on this machine (T10).
pub fn missing_notice(name: &str, machine: &str) -> String {
    crate::t!(
        "This channel is set to `{name}`, but {machine} isn't signed in to it yet, so this conversation runs on `default`.\n• To use `{name}`: send `login {name}`\n• To stay on `default`: send `account default`",
        "このチャンネルは `{name}` を使う設定ですが、{machine} ではまだ `{name}` にサインインしていないので、この会話は `default` で動かします。\n• `{name}` を使う: `login {name}` と送る\n• このまま `default` を使う: `account default` と送る"
    )
}

// ── the commands: `login <name>`, `logout <name>`, `account`, `account <name>` ──

impl Bridge {
    /// What the sign-in watch or a sign-in / sign-out found about account `name`.
    pub(super) fn on_account_signed_in(&mut self, name: &str, signed_in: bool, email: String) {
        if signed_in {
            self.accounts.signed_out.remove(name);
            accounts::was_signed_in(&accounts::folder(self.deps.dir.path(), &self.access.owner, name));
            self.forget_missing_told(name);
        } else {
            self.accounts.signed_out.insert(name.to_string());
        }
        if !email.is_empty() {
            self.accounts.emails.insert(name.to_string(), email);
        }
    }

    /// `login <name>` (and the bare `login` once there is an Owner, which is `login default`).
    pub(super) async fn account_login(&mut self, channel: &str, user: &str, root_ts: &str, name: &str) {
        let key = ThreadKey::new(channel, root_ts);
        // Only account names reach here: other words after the verb go to the agent as a sentence
        if !accounts::valid_name(name) {
            LogCtx::default().error("bridge", &format!("account command with a name that is not one: {name:?}"));
            return;
        }
        let machine = self.machine_name.clone();
        let dir = accounts::folder(self.deps.dir.path(), &self.access.owner, name);
        // macOS keeps the sign-in in the Keychain. Before the first sign-in of another account,
        // check that a separate config folder gets a Keychain item of its own: if it shared the
        // ordinary one, signing in would replace `default`'s sign-in
        if name != accounts::DEFAULT && !accounts::separate_sign_ins() && !accounts::holds_sign_in(&dir) {
            let split = self.keychain_split().await;
            LogCtx::default().info("bridge", &format!("login: does this Mac keep accounts apart: {split:?}"));
            match split {
                KeychainSplit::Apart => {}
                KeychainSplit::Shared => {
                    self.post(channel, root_ts, one_account_text(&machine), &key);
                    return;
                }
                KeychainSplit::Unknown => {
                    self.post(channel, root_ts, cannot_check_accounts_text(&machine), &key);
                    return;
                }
            }
        }
        // Another account is asked in its own folder even without agentgw's mark: one signed in
        // outside `login` gets the mark instead of a second sign-in (on a Mac, the check above
        // already made sure its folder keeps a sign-in of its own)
        let holds = accounts::holds_sign_in(&dir);
        if (holds || (name != accounts::DEFAULT && dir.is_dir()))
            && let Some(a) = self.deps.agent.auth_status(Some(dir.to_string_lossy().into_owned())).await
            && a.logged_in
        {
            if !holds {
                accounts::mark_signed_in(&dir);
            }
            self.on_account_signed_in(name, true, a.email.clone());
            LogCtx::default().info("bridge", &format!("login: account {name} is already signed in"));
            self.post(channel, root_ts, already_signed_in_text(&machine, name, &a.email), &key);
            return;
        }
        // `default` without its own sign-in runs on the one agents always had. When that one is
        // signed in, `account` shows it signed in, so `login` says so too instead of starting a
        // sign-in (2026-12-11: `account` said "not yet" and `login` began one, on Windows)
        if name == accounts::DEFAULT
            && !accounts::holds_sign_in(&dir)
            && !self.accounts.signed_out.contains(name)
            && let Some(a) = self.deps.agent.auth_status(None).await
            && a.logged_in
        {
            LogCtx::default().info("bridge", "login: default is already signed in on the ordinary sign-in");
            self.post(channel, root_ts, already_signed_in_ordinary_text(&machine, &a.email), &key);
            return;
        }
        self.start_login(channel.to_string(), user.to_string(), root_ts.to_string(), Some(name.to_string()));
    }

    /// Whether Claude Code on this Mac keeps the sign-in of a separate config folder apart from
    /// the ordinary one: asks `claude auth status` of the ordinary folder and of an empty one.
    async fn keychain_split(&self) -> KeychainSplit {
        let probe = self.deps.dir.path().join(".agentgw-keychain-probe");
        let _ = std::fs::remove_dir_all(&probe);
        if std::fs::create_dir_all(&probe).is_err() {
            return KeychainSplit::Unknown;
        }
        let ordinary = self.deps.agent.auth_status(None).await;
        let empty = self.deps.agent.auth_status(Some(probe.to_string_lossy().into_owned())).await;
        let _ = std::fs::remove_dir_all(&probe);
        keychain_split_of(ordinary.as_ref(), empty.as_ref())
    }

    /// The folder bare `logout` signs out: `default`'s once `login` signed it in, else agentgw's own.
    pub(super) fn logout_folder(&self) -> Option<String> {
        let dir = accounts::folder(self.deps.dir.path(), &self.access.owner, accounts::DEFAULT);
        (!self.access.owner.is_empty() && accounts::holds_sign_in(&dir)).then(|| dir.to_string_lossy().into_owned())
    }

    /// The answer to a command about an account that is missing here: never made, or made by a
    /// `login` that was not finished (`account` lists that one).
    fn missing_text(&self, name: &str) -> String {
        match accounts::folder(self.deps.dir.path(), &self.access.owner, name).is_dir() {
            true => not_signed_in_text(&self.machine_name, name),
            false => no_such_account_text(&self.machine_name, name),
        }
    }

    /// `logout <name>`: signs that account out and stops the conversations running on it. The
    /// others keep running.
    pub(super) async fn account_logout(&mut self, channel: &str, root_ts: &str, name: &str) {
        let key = ThreadKey::new(channel, root_ts);
        let machine = self.machine_name.clone();
        // Only account names reach here: other words after the verb go to the agent as a sentence
        if !accounts::valid_name(name) {
            LogCtx::default().error("bridge", &format!("account command with a name that is not one: {name:?}"));
            return;
        }
        let dir = accounts::folder(self.deps.dir.path(), &self.access.owner, name);
        // `default` without its own sign-in runs on the one agents always had: that is the one
        // `logout default` signs out, as the bare `logout` does. Signing out its empty folder said
        // "signed out" while it went on working
        if name == accounts::DEFAULT && !accounts::holds_sign_in(&dir) {
            self.user_logout(channel, root_ts);
            return;
        }
        if self.account_choice(name) == Choice::Missing {
            self.post(channel, root_ts, self.missing_text(name), &key);
            return;
        }
        let ctx = LogCtx::default();
        let _thinking = self.presence_hold(&key, crate::bridge::turn::Reason::Command("logout"));
        let folder = dir.to_string_lossy().into_owned();
        if let Err(why) = crate::bridge::command::agent::sign_out(self.deps.agent.as_ref(), Some(folder.clone())).await {
            ctx.error("bridge", &format!("logout: account {name}: {why}"));
            let command = self.deps.agent.sign_out_command(Some(&folder));
            let text = crate::bridge::command::agent::not_signed_out_text(&machine, Some(name), &why, &command);
            self.post(channel, root_ts, text, &key);
            return;
        }
        ctx.info("bridge", &format!("logout: account {name} signed out"));
        accounts::unmark_signed_in(&dir);
        self.on_account_signed_in(name, false, String::new());
        // Its conversations stop; their records stay, so `login` and a new message carry on
        let running: Vec<(ThreadKey, String)> = self
            .threads
            .entries
            .iter()
            .filter(|(_, e)| e.account.as_deref().unwrap_or(accounts::DEFAULT) == name)
            .filter_map(|(ts, e)| {
                let sid = e.agent_id.clone()?;
                self.conversation_alive(&sid).then_some(())?;
                Some((ThreadKey::new(e.channel_id.as_deref()?, ts), sid))
            })
            .collect();
        for (k, sid) in &running {
            ctx.info("bridge", &format!("logout: stopping {k} (account {name})"));
            self.terminate(k, Some(sid), None).await;
        }
        self.post(channel, root_ts, signed_out_text(&machine, name), &key);
    }

    /// `account`: this machine's accounts (T5), one heading each, with their sign-in, the channels
    /// using them and their usage **measured now** (every signed-in account, all at once).
    pub(super) async fn account_list(&mut self, channel: &str, root_ts: &str) {
        let key = ThreadKey::new(channel, root_ts);
        let _thinking = self.presence_hold(&key, crate::bridge::turn::Reason::Command("account"));
        let (state, owner) = (self.deps.dir.path().to_path_buf(), self.access.owner.clone());
        let mut names = accounts::names(&state, &owner);
        names.retain(|n| n != accounts::DEFAULT);
        names.insert(0, accounts::DEFAULT.to_string());
        // `claude auth status` and `/usage` for each, all at once. `default` without its own
        // sign-in is measured on the sign-in it runs on
        let mut asking = tokio::task::JoinSet::new();
        for (i, name) in names.iter().enumerate() {
            let dir = accounts::folder(&state, &owner, name);
            let holds = accounts::holds_sign_in(&dir);
            // Another account is always asked in its own folder: asking the ordinary one showed it
            // signed in, under `default`'s email, after its own sign-in was gone
            let folder = (holds || name != accounts::DEFAULT).then(|| dir.to_string_lossy().into_owned());
            let agent = self.deps.agent.clone();
            asking.spawn(async move {
                let a = agent.auth_status(folder.clone()).await;
                let usage = match &a {
                    Some(a) if a.logged_in => {
                        let raw = agent.probe_as(agent.usage_argv(), crate::bridge::Host::home(), folder).await.ok();
                        raw.and_then(|r| agent.usage_rows(&r))
                    }
                    _ => None,
                };
                (i, holds, a, usage)
            });
        }
        let mut found: Vec<(bool, Option<crate::agent::AuthStatus>, Option<Vec<crate::agent::UsageRow>>)> = vec![(false, None, None); names.len()];
        while let Some(Ok((i, holds, a, usage))) = asking.join_next().await {
            found[i] = (holds, a, usage);
        }
        // Another account signed in outside `login`, with no mark of agentgw's: it gets the mark
        // so its conversations run, as `account` shows. On a Mac only where each folder keeps its
        // own sign-in (where it does not, every folder answers with `default`'s)
        for (i, name) in names.iter().enumerate() {
            let (holds, a, _) = &found[i];
            if name == accounts::DEFAULT || *holds || !a.as_ref().is_some_and(|a| a.logged_in) {
                continue;
            }
            if accounts::separate_sign_ins() || self.keychain_split().await == KeychainSplit::Apart {
                LogCtx::default().info("bridge", &format!("account: {name} is signed in outside login — marking it signed in"));
                accounts::mark_signed_in(&accounts::folder(&state, &owner, name));
                found[i].0 = true;
            } else {
                // The answer was `default`'s sign-in, not this folder's: it has none of its own
                found[i] = (false, Some(crate::agent::AuthStatus { logged_in: false, email: String::new() }), None);
            }
        }
        let (machine, now) = (self.machine_name.clone(), self.deps.clock.now_ms());
        // Slack reads `*` and `` ` `` as marks only with a space or punctuation beside them, so they
        // never touch a Japanese letter here
        // First the account this channel uses: what the Owner looks for first
        let mine = self.channel_account(channel);
        let from = self
            .channel_account_from(channel)
            .map(|lead| crate::t!(" (taken over from #{lead})", " (#{lead} の設定を引き継いでいます)"))
            .unwrap_or_default();
        let mine_email = names
            .iter()
            .position(|n| *n == mine)
            .and_then(|i| found[i].1.as_ref().map(|a| a.email.clone()))
            .filter(|e| !e.is_empty())
            .map(|e| format!(" ({e})"))
            .unwrap_or_default();
        let top = crate::t!("👉 *This channel uses {mine}*{mine_email}{from}", "👉 *このチャンネルは {mine} を使っています*{mine_email}{from}");
        // No "accounts on <machine>, as of <time>" line under it: the Owner had it taken out (2026-12-07)
        // **Plain text, not one section block per account**: the blocks were folded behind "Show
        // more" in the Owner's Slack (2026-12-07, 17 lines), while a 29-line plain post was not
        let mut text = vec![top];
        // Email → the first account signed in with it: a later one says it is the same
        let mut seen: Vec<(String, String)> = Vec::new();
        // One block per account (the gap between blocks keeps them apart, like `usg`): a heading,
        // then one line per limit in the same form as `usg` (Owner's sample, 2026-12-06)
        for (name, (holds, a, usage)) in names.iter().zip(found) {
            let email = a.as_ref().map(|a| a.email.clone()).unwrap_or_default();
            if !email.is_empty() && holds {
                self.accounts.emails.insert(name.clone(), email.clone());
            }
            if let Some(rows) = &usage {
                self.accounts.usage.insert(name.clone(), (usage_line(rows, now), now));
            }
            let signed_in = counts_as_signed_in(a.as_ref().is_some_and(|a| a.logged_in), self.accounts.signed_out.contains(name));
            let users: Vec<String> = if name == accounts::DEFAULT {
                Vec::new()
            } else {
                self.accounts
                    .map
                    .iter()
                    .filter(|(_, v)| v["name"].as_str() == Some(name.as_str()) && v["machine"].as_str() == Some(machine.as_str()))
                    .map(|(c, _)| format!("<#{c}>"))
                    .collect()
            };
            let body = account_block_text(name, holds, a.as_ref(), signed_in, usage.as_deref(), &mut seen, &users);
            text.push(body);
        }
        // A blank line between accounts, and after the top line (the Owner, 2026-12-07: "too
        // cramped between accounts")
        let answer = text.join("\n\n");
        let api = self.deps.slack.clone();
        let (ch, root) = (channel.to_string(), root_ts.to_string());
        crate::i18n::spawn(async move {
            if let Err(e) = api.post_message_no_unfurl(&ch, &answer, Some(&root)).await {
                LogCtx { session_id: None, thread_key: Some(key) }.error("bridge", &format!("could not post the account list to {ch}: {e}"));
            }
        });
    }

    /// `account <name>`: this channel's new conversations use `name` (T6).
    pub(super) async fn account_set(&mut self, channel: &str, root_ts: &str, name: &str) {
        let key = ThreadKey::new(channel, root_ts);
        let machine = self.machine_name.clone();
        // Only account names reach here: other words after the verb go to the agent as a sentence
        if !accounts::valid_name(name) {
            LogCtx::default().error("bridge", &format!("account command with a name that is not one: {name:?}"));
            return;
        }
        match self.account_choice(name) {
            Choice::Missing => {
                self.post(channel, root_ts, self.missing_text(name), &key);
                return;
            }
            Choice::SignedOut => {
                self.post(channel, root_ts, not_signed_in_text(&machine, name), &key);
                return;
            }
            Choice::Folder(_) | Choice::Inherited => {}
        }
        let _thinking = self.presence_hold(&key, crate::bridge::turn::Reason::Command("account"));
        let email = match self.account_dir(name) {
            Ok(dir) => self.deps.agent.auth_status(dir).await.map(|a| a.email).unwrap_or_default(),
            Err(_) => String::new(),
        };
        let answer = match self.accounts.ask.clone() {
            Some(ask) => {
                let (channel, name) = (channel.to_string(), name.to_string());
                ask.ask(|req_id| crate::bridge::gateway::link::LinkFrame::SetAccount { req_id, channel, name }).await
            }
            // A Bridge on its own: no team to pass the choice on to, so it is kept here
            None => self.set_account_alone(channel, name),
        };
        let answer = match answer {
            Ok(a) => a,
            Err(e) => {
                LogCtx::default().error("bridge", &format!("account: could not record {name} for {channel}: {e}"));
                self.post(channel, root_ts, crate::t!(
                    "Couldn't change this channel's account (the gateway didn't answer, or the change couldn't be saved). Send it again in a moment.",
                    "このチャンネルのアカウントを変えられませんでした(ゲートウェイが答えなかったか、記録に書けませんでした)。少し待ってから、もう一度送ってください。"
                ), &key);
                return;
            }
        };
        LogCtx::default().info("bridge", &format!("account: {channel} now uses {name}"));
        // Known here at once (the gateway's list is read again only every few minutes)
        if name == accounts::DEFAULT {
            self.accounts.map.remove(channel);
        } else {
            self.accounts.map.insert(channel.to_string(), serde_json::json!({"name": name, "from": "", "from_name": "", "channel_name": channel, "machine": self.machine_name}));
        }
        let running = self.switch_channel_threads(channel, name);
        let mut text = switched_text(name, &email, running);
        if answer["role"].as_str() == Some("lead")
            && let Some(team) = answer["team"].as_str().filter(|t| !t.is_empty())
        {
            text = format!("{text}\n{}", crate::t!(
                "Repo channels of the team `{team}` follow this too, unless they chose their own.",
                "Team `{team}` の Repo のチャンネルも、自分で別のアカウントを選んでいなければ、これに従います。"
            ));
        }
        self.post(channel, root_ts, text, &key);
        self.accounts_read_now();
        self.stop_switched().await;
    }

    /// The channel switched to `name`: every thread of it carries on on `name` from now on (its
    /// record says which account it runs on), and the conversations running in it are stopped once
    /// they are quiet. Threads of channels that only follow it (a Lead's Repo channels) are left as
    /// they are. Returns how many were running.
    fn switch_channel_threads(&mut self, channel: &str, name: &str) -> usize {
        let roots: Vec<String> = self
            .threads
            .entries
            .iter()
            .filter(|(_, e)| e.channel_id.as_deref() == Some(channel))
            .map(|(ts, _)| ts.clone())
            .collect();
        for root in roots {
            self.record_thread_account(&root, Some(name));
        }
        self.queue_moved_conversations(Some(channel), None)
    }

    /// Stops the conversations waiting in [`AccountState::switching`] that are quiet now: not in a
    /// turn, nothing waiting to be handed to them, no one's answer or permission pending. Run on
    /// every tick and right after `account <name>`.
    pub(super) async fn stop_switched(&mut self) {
        if self.accounts.switching.is_empty() {
            return;
        }
        let waiting: HashSet<ThreadKey> = self
            .perm_pending
            .values()
            .map(|p| ThreadKey::new(&p.channel, &p.thread_ts))
            .chain(self.confirm_pending.values().map(|p| ThreadKey::new(&p.channel, &p.thread_ts)))
            .collect();
        let keys = std::mem::take(&mut self.accounts.switching);
        for key in keys {
            let (_, root) = key.split();
            let root = root.unwrap_or_default();
            let Some(sid) = self.threads.get(&root).and_then(|e| e.agent_id.clone()) else { continue };
            if !self.conversation_alive(&sid) {
                continue; // gone already: the next message starts it on the new account
            }
            let in_turn = !matches!(self.activity.lock().map(|a| a.settled(&key)), Ok(Some(true)) | Ok(None));
            let owed = self.threads.get(&root).is_some_and(|e| !e.ask_owed.is_empty());
            let busy = in_turn
                || owed
                || self.workers.is_starting(&sid)
                || !self.ledger.pending(&key).is_empty()
                || waiting.contains(&key);
            // On an account at its limit it will never be quiet in a useful way (its turn fails, the
            // answer it owes never comes): stop it now, so its requests run on the new account
            let at_limit = self.switched_off_a_limit(&key);
            if busy && !at_limit {
                self.accounts.switching.push(key);
                continue;
            }
            if at_limit {
                self.requeue_switched(&key);
            }
            self.accounts.switch_sent.remove(&key);
            let account = self.threads.get(&root).and_then(|e| e.account.clone()).unwrap_or_else(|| accounts::DEFAULT.to_string());
            let why = if at_limit { format!("its old account {} is at its limit", self.running_account(&root)) } else { "it is quiet".to_string() };
            LogCtx { session_id: Some(sid.clone()), thread_key: Some(key.clone()) }
                .info("bridge", &format!("account: stopping {key} ({why}) — its channel switched to {account}; the next message carries it on there"));
            self.terminate(&key, Some(&sid), None).await;
        }
        let still = &self.accounts.switching;
        self.accounts.switch_sent.retain(|k, _| still.contains(k));
    }

    /// Before stopping a conversation left on an account at its limit: the messages it was handed
    /// since the switch and has not answered are kept again, under that old account, so the next
    /// tick hands them to the thread's new account (`release_held`).
    pub(super) fn requeue_switched(&mut self, key: &ThreadKey) {
        let Some(sent) = self.accounts.switch_sent.remove(key) else { return };
        let pending = self.ledger.pending(key);
        let root = key.split().1.unwrap_or_default();
        let old = self.running_account(&root);
        let mut ids = Vec::new();
        for msg in sent.into_iter().filter(|m| pending.contains(&m.ts)) {
            LogCtx { session_id: None, thread_key: Some(key.clone()) }
                .info("bridge", &format!("account: {old} is at its limit — keeping msg={} to hand to the thread's new account", msg.ts));
            ids.push(msg.ts.clone());
            self.hold(&old, self.deps.clock.now_ms(), msg);
        }
        // Handed again later: no longer owed by this conversation
        self.ledger.disposed(key, &ids);
    }

    /// `account <name>` on a Bridge with no gateway: the choice is kept in this state directory.
    fn set_account_alone(&mut self, channel: &str, name: &str) -> Result<serde_json::Value, String> {
        const FILE: &str = "channel-accounts.json";
        let mut v = self.deps.dir.read_json_or(FILE, serde_json::json!({"channels": {}}));
        v["channels"][channel] = name.into();
        self.deps.dir.write_json_atomic(FILE, &v).map_err(|e| e.to_string())?;
        if name == accounts::DEFAULT {
            self.accounts.map.remove(channel);
        } else {
            self.accounts.map.insert(channel.to_string(), serde_json::json!({"name": name, "from": "", "from_name": "", "channel_name": channel, "machine": self.machine_name}));
        }
        Ok(serde_json::json!({}))
    }

}

/// What each `account-change` setting does, in a few words.
fn copy_mode_words(mode: accounts::CopyMode) -> String {
    match mode {
        accounts::CopyMode::AskOnce => crate::t!("ask once per channel and account", "チャンネルとアカウントごとに1回聞く"),
        accounts::CopyMode::AskEvery => crate::t!("ask every time", "毎回聞く"),
        accounts::CopyMode::AskNever => crate::t!("never ask", "聞かない"),
    }
}

/// `account-change` with no value: the setting now, and the three to choose from (in the shape
/// of `effort` and `mode`).
fn account_copy_text(mode: accounts::CopyMode, _allowed: Option<&HashSet<String>>) -> String {
    let name = mode.as_str();
    let words = copy_mode_words(mode);
    let choices = accounts::CopyMode::ALL
        .iter()
        .map(|m| {
            let default = if *m == accounts::CopyMode::AskOnce { crate::t!(" (default)", "(既定)") } else { String::new() };
            format!("`{}`{default}", m.as_str())
        })
        .collect::<Vec<_>>()
        .join(&crate::t!(" · ", "・"));
    crate::t!(
        "Account change: *{name}* ({words})\nChoices: {choices}",
        "アカウントを移す時の確認: *{name}*({words})\n選べる値: {choices}"
    )
}

/// `account-change <setting>` went through.
fn account_copy_changed_text(mode: accounts::CopyMode) -> String {
    let name = mode.as_str();
    let words = copy_mode_words(mode);
    crate::t!("✅ Set account change to *{name}* ({words}).", "✅ アカウントを移す時の確認を *{name}*({words})にしました。")
}

fn already_signed_in_text(machine: &str, name: &str, email: &str) -> String {
    let who = if email.is_empty() { String::new() } else { crate::t!(" as {email}", " {email} で") };
    crate::t!(
        "`{name}` on {machine} is already signed in{who}. To sign in with another Claude account, send `logout {name}`, then `login {name}`.",
        "{machine} の `{name}` は、既に{who}サインインしています。別の Claude のアカウントでサインインし直すには、 `logout {name}` のあとに `login {name}` を送ってください。"
    )
}

/// `login` of a `default` running on the sign-in Claude Code already had on the machine. No
/// `logout` hint: `logout default` would not touch that sign-in.
fn already_signed_in_ordinary_text(machine: &str, email: &str) -> String {
    let who = if email.is_empty() { String::new() } else { crate::t!(" as {email}", " {email} で") };
    crate::t!(
        "`default` on {machine} is already signed in{who}, using the sign-in Claude Code already had there. Nothing else to do.",
        "{machine} の `default` は、既に{who}サインインしています(Claude Code に元からあるサインインです)。このままで使えます。"
    )
}

fn no_such_account_text(machine: &str, name: &str) -> String {
    crate::t!(
        "There is no account `{name}` on {machine}.",
        "{machine} に `{name}` というアカウントはありません。"
    )
}

fn not_signed_in_text(machine: &str, name: &str) -> String {
    crate::t!(
        "`{name}` on {machine} is not signed in. Send `login {name}` first.",
        "{machine} の `{name}` はサインインしていません。先に `login {name}` と送ってください。"
    )
}

fn signed_out_text(machine: &str, name: &str) -> String {
    crate::t!(
        "Signed `{name}` out on {machine} and stopped the conversations running on it. Requests in channels set to it won't run until you send `login {name}`.",
        "{machine} の `{name}` をサインアウトしました。このアカウントで動いていた会話を止めました。このアカウントを選んでいるチャンネルの依頼は、 `login {name}` でサインインし直すまで動きません。"
    )
}

/// Whether a separate config folder keeps its own sign-in on this Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeychainSplit {
    /// An empty folder is signed out while the ordinary one is signed in: each folder has its own
    Apart,
    /// An empty folder is signed in too: every folder reads the ordinary sign-in
    Shared,
    /// Couldn't tell (the ordinary folder is signed out, or `claude auth status` gave no answer)
    Unknown,
}

/// [`KeychainSplit`] from `claude auth status` of the ordinary folder and of an empty one.
pub(crate) fn keychain_split_of(ordinary: Option<&crate::agent::AuthStatus>, empty: Option<&crate::agent::AuthStatus>) -> KeychainSplit {
    match (ordinary, empty) {
        (Some(o), Some(e)) if o.logged_in => {
            if e.logged_in {
                KeychainSplit::Shared
            } else {
                KeychainSplit::Apart
            }
        }
        _ => KeychainSplit::Unknown,
    }
}

fn one_account_text(machine: &str) -> String {
    crate::t!(
        "Other accounts can't be added on {machine}. Claude Code on this Mac reads the same sign-in from the Keychain for every account, so signing in to another one would replace `default`'s.",
        "{machine} では、 `default` 以外のアカウントを足せません。この Mac の Claude Code は、どのアカウントでもキーチェーンの同じサインインを読むので、別のアカウントでサインインすると `default` のサインインが置き換わってしまいます。"
    )
}

fn cannot_check_accounts_text(machine: &str) -> String {
    crate::t!(
        "Couldn't add an account on {machine}: whether this Mac keeps each account's sign-in apart can only be checked while `default` is signed in. Send `login` to sign `default` in first, then send this again.",
        "{machine} にアカウントを足せませんでした。この Mac がアカウントごとにサインインを分けておけるかは、 `default` がサインインしている時にしか確かめられません。先に `login` を送って `default` にサインインし、そのあとでもう一度送ってください。"
    )
}

/// Whether `account` shows `name` as signed in: what `claude auth status` says of the folder it
/// runs on, unless the sign-in watch saw it signed out. `default` without agentgw's own sign-in
/// runs on the sign-in agents always had (the ordinary config folder, or the Keychain on macOS),
/// so that is the one asked; it showed "not yet" on Windows and Linux while it worked (2026-12-11).
pub(crate) fn counts_as_signed_in(logged_in: bool, watch_saw_out: bool) -> bool {
    logged_in && !watch_saw_out
}

/// One account in `account`'s list, as one block's text:
/// `*default* alice@…` and under it one indented line per limit,
/// `` `5時間        <bar>` 13% 使用 - 12/06 16:30 JST にリセット (このペースだと … ごろに上限に達します)``.
/// `seen` holds the emails of the accounts above it: a later account on the same Claude account is
/// its heading only, saying its usage is that one's. A `default` never signed in, a signed-out account and one whose sign-in could not be read
/// are a single line.
pub(crate) fn account_block_text(
    name: &str,
    holds: bool,
    auth: Option<&crate::agent::AuthStatus>,
    signed_in: bool,
    usage: Option<&[crate::agent::UsageRow]>,
    seen: &mut Vec<(String, String)>,
    users: &[String],
) -> String {
    // `default` signed in nowhere: just that (Owner, 2026-12-06). A `default` that runs on a
    // sign-in made outside agentgw is shown as signed in, on every OS
    if name == accounts::DEFAULT && !holds && !signed_in {
        return crate::t!("*default* sign-in: not yet", "*default* サインイン: まだです");
    }
    let email = auth.map(|a| a.email.clone()).unwrap_or_default();
    let Some(_) = auth else {
        return crate::t!("❔ *{name}* - sign-in couldn't be checked", "❔ *{name}* - サインインを確かめられませんでした");
    };
    if !signed_in {
        let cmd = if name == accounts::DEFAULT { "login".to_string() } else { format!("login {name}") };
        let who = if email.is_empty() { format!("*{name}*") } else { format!("*{name}* {email}") };
        return crate::t!("❌ {who} - signed out. Send `{cmd}` to sign in", "❌ {who} - サインインが切れています。 `{cmd}` と送ってください");
    }
    let limits = usage.map(|rows| {
        crate::bridge::command::agent::UsageReport { rows, projection: Some((crate::clock::WallClock::now_here(), 300)) }.limits()
    });
    let full = limits.as_ref().is_some_and(|l| l.iter().any(|l| l.full));
    let mut head = format!("*{name}*");
    // The same Claude account as one above: its usage is that one's, so it is not shown twice
    let mut same_as = None;
    if !email.is_empty() {
        head.push(' ');
        head.push_str(&email);
        match seen.iter().find(|(e, _)| *e == email) {
            Some((_, first)) => same_as = Some(first.clone()),
            None => seen.push((email.clone(), name.to_string())),
        }
    }
    // A used-up account's mark goes after its name and email (the Owner, 2026-12-07)
    if full {
        head.push_str(" ⛔");
    }
    if let Some(first) = &same_as {
        head.push_str(&crate::t!(
            " — same account as {first}, so the usage is the same",
            " — {first} と同じアカウントなので、利用量も同じです"
        ));
    }
    if !users.is_empty() {
        let channels = users.join(" ");
        head.push_str(&crate::t!(" · used by {channels}", " ・ 使用中: {channels}"));
    }
    if same_as.is_some() {
        return head;
    }
    let mut lines = vec![head];
    match limits {
        None => lines.push(format!("\u{2003}{}", crate::t!("usage couldn't be read", "利用量を読み取れませんでした"))),
        Some(limits) => {
            // The name inside the bar's code span: there every Latin letter and space is one
            // fixed width, and the names differ only in Latin letters (`5時間` / `1週間(Fable)`), so
            // padding to the same number of letters lines the bars up whatever a Japanese letter's width
            let widest = limits.iter().map(|l| l.label.chars().count()).max().unwrap_or(0);
            let now = crate::clock::now_ms();
            for l in &limits {
                let pad = " ".repeat(widest - l.label.chars().count() + 1);
                // The percentage inside the fixed-width span, right-aligned to 4 (`  9%` / `100%`),
                // so the 🔄 after the span starts in one column (the Owner, 2026-12-07)
                let pct = format!("{}%", l.pct);
                let line = format!("\u{2003}`{}{pad}{} {pct:>4}`", l.label, account_bar(&l.pct));
                let tail = limit_tail(l, now);
                lines.push(if tail.is_empty() { line } else { format!("{line} {tail}") });
            }
        }
    }
    lines.join("\n")
}

/// The bar of a limit in `account`'s list: 19 wide, as in the Owner's sample (2026-12-07).
fn account_bar(pct: &str) -> String {
    crate::bridge::command::agent::UsageReport::bar(pct.parse().unwrap_or(0.0), 19)
}

/// What follows a limit's percentage in `account`'s list, in the form the Owner wrote (2026-12-07):
/// `🔄 12/07 02:30 JST ( あと 1時間55分 )`, and with an expected hit
/// `🔄 12/12 12:00 JST ( あと 4日11時間 ⚠️ 12/09 05:09 JST に上限に達します)`.
/// Empty for a limit with no reset time.
pub(crate) fn limit_tail(l: &crate::bridge::command::agent::Limit, now_ms: u64) -> String {
    let Some(when) = &l.reset else { return String::new() };
    let mut out = format!(":arrows_counterclockwise: {when} ");
    let left = l.reset_ms.filter(|ms| *ms > now_ms).map(|ms| time_left(ms - now_ms));
    match (left, &l.hit) {
        (Some(left), Some(hit)) => out.push_str(&crate::t!(
            "( {left} left :warning: expected to reach limit at {hit})",
            "( あと {left} :warning: {hit} に上限に達します)"
        )),
        (Some(left), None) => out.push_str(&crate::t!("( {left} left )", "( あと {left} )")),
        (None, Some(hit)) => out.push_str(&crate::t!(
            "( :warning: expected to reach limit at {hit})",
            "( :warning: {hit} に上限に達します)"
        )),
        (None, None) => {
            out.pop();
        }
    }
    out
}

/// How long until a moment, the two largest units: `4日11時間` / `1時間55分` / `12分`
/// (English `4d 11h` / `1h 55m` / `12m`).
fn time_left(ms: u64) -> String {
    let minutes = ms / 60_000;
    let (d, h, m) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    if d > 0 {
        crate::t!("{d}d {h}h", "{d}日{h}時間")
    } else if h > 0 {
        crate::t!("{h}h {m}m", "{h}時間{m}分")
    } else {
        crate::t!("{m}m", "{m}分")
    }
}

/// Short names of `/usage`'s rows: `5-hour` / `weekly` / `weekly (Fable)`.
pub(crate) fn short_limit(label: &str) -> String {
    let l = label.to_ascii_lowercase();
    if l.contains("current session") {
        return crate::t!("5-hour", "5時間");
    }
    if l.contains("current week") {
        let inner = label
            .find('(')
            .zip(label.rfind(')'))
            .filter(|(a, b)| a < b)
            .map(|(a, b)| label[a + 1..b].trim().to_string())
            .filter(|x| !x.eq_ignore_ascii_case("all models") && !x.is_empty());
        return match inner {
            Some(x) => {
                let ja = x.strip_suffix(" only").map(|m| format!("{m} だけ")).unwrap_or_else(|| x.clone());
                crate::t!("weekly ({x})", "1週間({ja})")
            }
            None => crate::t!("weekly", "1週間"),
        };
    }
    label.to_string()
}

/// One account's usage in words: `5-hour 14%, weekly 15% (as of 10:14 JST)`, or, at a limit,
/// which limit and when it comes back.
pub(super) fn usage_line(rows: &[crate::agent::UsageRow], now: u64) -> String {
    let rows: Vec<&crate::agent::UsageRow> = rows.iter().filter(|r| crate::agent::UsageRow::window_minutes(&r.label, 300).is_some()).collect();
    let full: Vec<&&crate::agent::UsageRow> = rows.iter().filter(|r| r.pct.parse::<f64>().unwrap_or(0.0) >= 100.0).collect();
    if !full.is_empty() {
        // The one that comes back last is the one that holds
        let at = full
            .iter()
            .filter_map(|r| crate::clock::WallClock::parse_reset_epoch(&r.reset, now).map(|ms| (ms, *r)))
            .max_by_key(|(ms, _)| *ms);
        return match at {
            Some((ms, r)) => {
                let limit = short_limit(&r.label);
                let when = crate::bridge::limits::when(ms);
                crate::t!("reached the {limit} limit; it comes back at {when}", "{limit}の上限に達しています。戻るのは {when} です")
            }
            None => {
                let limit = short_limit(&full[0].label);
                crate::t!("reached the {limit} limit", "{limit}の上限に達しています")
            }
        };
    }
    let parts: Vec<String> = rows.iter().map(|r| format!("{} {}%", short_limit(&r.label), r.pct)).collect();
    let at = format!("{} {}", crate::clock::WallClock::here(now).format("%H:%M"), crate::clock::zone_abbrev_at(now));
    let parts = parts.join(crate::t!(", ", "・").as_str());
    crate::t!("{parts} (as of {at})", "{parts}({at} 時点)")
}

/// The answer to `account <name>`: `running` = how many conversations of the channel restart on it.
pub(crate) fn switched_text(name: &str, email: &str, running: usize) -> String {
    let who = if email.is_empty() { format!("`{name}`") } else { format!("`{name}` ({email})") };
    if running == 0 {
        crate::t!(
            "This channel now uses {who}. New conversations start on it.",
            "このチャンネルは、これから {who} で動きます。新しい会話から、このアカウントになります。"
        )
    } else {
        crate::t!(
            "This channel now uses {who}. Its running conversations restart on it, keeping what was said: each one stops once it has finished what it is doing, and carries on on {who} with the next message.",
            "このチャンネルの会話を、{who} で起動し直します。動いている会話は、今の返事が終わったところで止め、次に書いた時に、続きから {who} で動きます。"
        )
    }
}

/// Every text these accounts post that cannot be made on the spot, with where it appears: printed
/// by `show_the_account_texts` for review.
#[cfg(test)]
pub(crate) fn sample_texts() -> Vec<(&'static str, String)> {
    use crate::bridge::command::agent::{login_url_text, signed_in_text};
    use crate::bridge::limits as l;
    let reset = 1_796_709_600_000u64; // 12/8 15:00 JST
    vec![
        ("T1 login acc-jp (thread)", login_url_text("dock", Some("acc-jp"), "https://claude.ai/oauth/authorize?…")),
        ("T1 login (thread)", login_url_text("dock", Some("default"), "https://claude.ai/oauth/authorize?…")),
        ("T1b sign-in replaced by a new one in the channel (its thread)", crate::bridge::command::agent::login_replaced_text(Some("acc-jp"))),
        ("T1c signed in from another channel (thread of the open sign-in)", crate::bridge::command::agent::signed_in_elsewhere_text(Some("acc-jp"))),
        ("T2 signed in, default (thread)", signed_in_text("dock", "default", "alice@example.com")),
        ("T2 signed in, acc-jp (thread)", signed_in_text("dock", "acc-jp", "alice@example.org")),
        ("T4 account <name>, conversations running (thread)", switched_text("acc-eu", "alice@example.com", 2)),
        ("T3 already signed in (thread)", already_signed_in_text("dock", "acc-jp", "alice@example.org")),
        ("T3 already signed in, ordinary sign-in (thread)", already_signed_in_ordinary_text("dock", "alice@example.org")),
        ("T7 no such account (thread)", no_such_account_text("dock", "acc-us")),
        ("T8 not signed in (thread)", not_signed_in_text("dock", "acc-jp")),
        ("T9 logout acc-jp (thread)", signed_out_text("dock", "acc-jp")),
        ("T9b logout acc-jp failed (thread)", crate::bridge::command::agent::not_signed_out_text("dock", Some("acc-jp"), "claude auth logout: exit 1", "claude auth logout")),
        ("T9c logout failed (thread)", crate::bridge::command::agent::not_signed_out_text("dock", None, "claude auth logout: exit 1", "claude auth logout")),
        ("T10 account missing here (thread, once)", missing_notice("acc-jp", "winpc")),
        ("T10b account signed out, request not run (thread)", signed_out_notice("acc-jp")),
        ("T11 limit (Owner's DM)", l::limit_dm_text("dock", "acc-jp", "alice@example.org", &["<#C1>".into(), "<#C2>".into()], reset)),
        ("T12 request kept (thread)", l::held_notice("acc-jp", reset)),
        ("T13 kept request passed on (thread)", l::released_notice()),
        ("limit more than a day away (thread)", crate::bridge::turn::limited_notice(reset)),
        ("T14 sign-in expired (Owner's DM)", l::signed_out_dm_text("dock", "acc-jp", "alice@example.org")),
        ("T16 laptop Mac, login <name>, one sign-in for all (thread)", one_account_text("laptop")),
        ("T16b laptop Mac, login <name>, default signed out (thread)", cannot_check_accounts_text("laptop")),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another account is offered on a Mac only when an empty config folder is signed out while
    /// the ordinary one is signed in.
    #[test]
    fn a_mac_keeps_accounts_apart_only_when_an_empty_folder_is_signed_out() {
        let a = |logged_in| Some(crate::agent::AuthStatus { logged_in, email: String::new() });
        assert_eq!(keychain_split_of(a(true).as_ref(), a(false).as_ref()), KeychainSplit::Apart);
        assert_eq!(keychain_split_of(a(true).as_ref(), a(true).as_ref()), KeychainSplit::Shared);
        assert_eq!(keychain_split_of(a(false).as_ref(), a(false).as_ref()), KeychainSplit::Unknown);
        assert_eq!(keychain_split_of(None, a(false).as_ref()), KeychainSplit::Unknown);
        assert_eq!(keychain_split_of(a(true).as_ref(), None), KeychainSplit::Unknown);
    }

    /// The `account-change` answers, in both languages, as the thread sees them.
    #[test]
    fn account_copy_says_the_setting_and_how_to_change_it() {
        use crate::i18n::{with, Lang};
        let allowed: HashSet<String> = ["alice@example.com (Example Inc)".to_string()].into();
        for lang in [Lang::Ja, Lang::En] {
            for mode in accounts::CopyMode::ALL {
                let shown = with(lang, || account_copy_text(mode, Some(&allowed)));
                eprintln!("--- {lang:?} {} ---\n{shown}", mode.as_str());
                assert!(shown.contains(&format!("*{}*", mode.as_str())), "{shown}");
                assert!(shown.lines().count() == 2 && shown.contains("`ask-never`"), "{shown}");
            }
            let none = with(lang, || account_copy_text(accounts::CopyMode::AskOnce, None));
            eprintln!("--- {lang:?} none ---\n{none}");
            let changed = with(lang, || account_copy_changed_text(accounts::CopyMode::AskNever));
            eprintln!("--- {lang:?} changed ---\n{changed}");
        }
    }
}
