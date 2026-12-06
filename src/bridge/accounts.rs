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
use crate::chat::ThreadKey;
use crate::log::LogCtx;
use std::collections::{HashMap, HashSet};

/// How often the gateway's choices are read again.
const READ_EVERY_MS: u64 = 2 * 60_000;

#[derive(Default)]
pub struct AccountState {
    /// Where to ask the gateway. `None` = a Bridge on its own: every channel uses `default`.
    pub ask: Option<crate::bridge::machine::GatewayAsk>,
    /// The gateway's last answer: channel → `{"name", "from", "from_name", "channel_name", "machine"}`.
    pub map: serde_json::Map<String, serde_json::Value>,
    pub read_at_ms: u64,
    /// Accounts the sign-in watch found signed out (a credentials file can outlive its sign-in).
    pub signed_out: HashSet<String>,
    /// (channel, account) pairs whose thread was told the account is missing here — once each.
    pub missing_told: HashSet<(String, String)>,
    /// The config folder each warm pool agent was started with. A pool agent is only handed to a
    /// conversation that would run on the same one.
    pub pool_dirs: HashMap<String, Option<String>>,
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
            }
            Err(e) => LogCtx::default().info("bridge", &format!("accounts: could not read the choices from the gateway: {e}")),
        }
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
        if self.account_choice(&name) == Choice::Missing {
            let told = (channel.to_string(), name.clone());
            if self.accounts.missing_told.insert(told)
                && let (ch, Some(ts)) = key.split()
            {
                let machine = self.machine_name.clone();
                self.post(&ch, &ts, missing_notice(&name, &machine), key);
            }
            LogCtx::default().info("bridge", &format!("accounts: {channel} chose {name}, which this machine does not have — using default"));
            return self.account_dir(accounts::DEFAULT).map(|d| (accounts::DEFAULT.to_string(), d)).map_err(|n| signed_out_notice(&n));
        }
        self.account_dir(&name).map(|d| (name, d)).map_err(|n| signed_out_notice(&n))
    }

    /// What the conversation of thread `root_ts` is woken on: the account it started on.
    pub(super) fn thread_account(&self, root_ts: &str) -> Result<(String, Option<String>), String> {
        let name = self.threads.get(root_ts).and_then(|e| e.account.clone()).unwrap_or_else(|| accounts::DEFAULT.to_string());
        self.account_dir(&name).map(|d| (name, d)).map_err(|n| signed_out_notice(&n))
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

    /// The config folder warm pool agents start with: `default`'s. `Err` = `default` is signed out
    /// (no pool agents then).
    pub(super) fn pool_config_dir(&self) -> Result<Option<String>, String> {
        self.account_dir(accounts::DEFAULT)
    }

    /// Whether warm pool agent `sid` runs on `dir`.
    pub(super) fn pool_runs_on(&self, sid: &str, dir: &Option<String>) -> bool {
        self.accounts.pool_dirs.get(sid).unwrap_or(&None) == dir
    }
}

/// The thread is told: the account its channel chose is signed out, so nothing ran.
pub fn signed_out_notice(name: &str) -> String {
    crate::t!(
        "The sign-in of `{name}` has expired, so this request can't run. Send `login {name}`, then send it again.",
        "`{name}` のサインインが切れているので、この依頼は動かせません。`login {name}` と送ってから、もう一度送ってください。"
    )
}

/// The thread is told once: the account its channel chose is not on this machine (T10).
pub fn missing_notice(name: &str, machine: &str) -> String {
    crate::t!(
        "This channel is set to `{name}`, but {machine} has no such account, so this conversation uses `default`. Send `login {name}` here to add it.",
        "このチャンネルは `{name}` を使う設定ですが、{machine} にそのアカウントが無いので、この会話は `default` で動かします。ここで `login {name}` と送ると足せます。"
    )
}
