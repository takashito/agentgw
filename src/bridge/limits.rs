//! Usage limits per Claude Code account, and the requests kept while one is at its limit.
//!
//! Each account has its own limit: `default`'s is [`Bridge::limited_until_ms`] (as before accounts),
//! the others are in [`AccountState::limits`]. A channel on one account keeps working while
//! another account is at its limit.
//!
//! While an account is at its limit, a request for it is **kept** (up to [`HOLD_MAX_MS`]) and handed
//! to Claude at the reset; the Owner hears once per account and reset. A reset further away than
//! that is answered as before (send it again later). Nothing is moved to another account.
//!
//! The kept requests live in [`HELD_FILE`], so a restart does not lose them.

use crate::accounts;
use crate::bridge::{Bridge, ProbeDone};
use crate::chat::{InboundMsg, ThreadKey};
use crate::log::LogCtx;

/// The longest a request is kept for an account to come back.
pub const HOLD_MAX_MS: u64 = 24 * 3_600_000;
const HELD_FILE: &str = "held-requests.json";
/// How often each account's sign-in is checked (as the machine's own is).
const SIGN_IN_EVERY_MS: u64 = 12 * 3_600_000;

/// A request kept until its account comes back.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Held {
    pub account: String,
    /// When the account is expected back.
    pub until_ms: u64,
    /// When it was first kept (the 24 hours count from here, across resets that moved).
    pub held_at_ms: u64,
    pub msg: InboundMsg,
}

impl Bridge {
    /// When account `name`'s limit lifts (0 or past = not at its limit).
    pub(super) fn limit_of(&self, name: &str) -> u64 {
        if name == accounts::DEFAULT {
            self.limited_until_ms
        } else {
            self.accounts.limits.get(name).copied().unwrap_or(0)
        }
    }

    /// Account `name` is at its limit until `reset` (0 lifts it). `channel` is where it was seen,
    /// for the Owner's notice. The Owner hears once per account and reset.
    pub(super) fn set_limit(&mut self, name: &str, reset: u64, channel: Option<&str>) {
        if name == accounts::DEFAULT {
            self.limited_until_ms = reset;
        } else if reset == 0 {
            self.accounts.limits.remove(name);
        } else {
            self.accounts.limits.insert(name.to_string(), reset);
        }
        if reset > self.deps.clock.now_ms() {
            self.limit_dm(name, reset, channel);
        }
    }

    /// The account a message in `channel` / thread `root_ts` would run on: its conversation's when
    /// the thread has one, else the channel's choice (`default` when this machine lacks it).
    pub(super) fn message_account(&self, channel: &str, root_ts: &str) -> String {
        if let Some(e) = self.threads.get(root_ts)
            && e.agent_id.is_some()
        {
            return e.account.clone().unwrap_or_else(|| accounts::DEFAULT.to_string());
        }
        let name = self.channel_account(channel);
        if self.account_choice(&name) == accounts::Choice::Missing { accounts::DEFAULT.to_string() } else { name }
    }

    /// The gate for a message at its account's limit. `true` = taken care of (kept or refused).
    pub(super) fn limit_gate(&mut self, msg: &InboundMsg, key: &ThreadKey, root_ts: &str) -> bool {
        let account = self.message_account(&msg.channel, root_ts);
        let (now, until) = (self.deps.clock.now_ms(), self.limit_of(&account));
        let plain = msg.reaction.is_none() && msg.deleted_ts.is_none() && msg.edited.is_none();
        let ctx = LogCtx { session_id: None, thread_key: Some(key.clone()) };
        if now >= until {
            if !self.accounts.switching.contains(key) {
                return false;
            }
            // The channel switched, but this thread's conversation still runs on the old account
            if plain && self.switched_off_a_limit(key) {
                // That account is at its limit: handing it there fails. Kept for a moment instead,
                // and handed to the new account once the old conversation is stopped (next tick)
                let old = self.running_account(root_ts);
                ctx.info("bridge", &format!("usage limit: {key} still runs on {old}, which is at its limit — keeping msg={} for {account}", msg.ts));
                self.hold(&old, now, msg.clone());
                return true;
            }
            // Remembered, in case the old account turns out to be at its limit on this turn
            let sent = self.accounts.switch_sent.entry(key.clone()).or_default();
            if plain && sent.len() < 20 {
                sent.push(msg.clone());
            }
            return false;
        }
        if plain && until - now <= HOLD_MAX_MS {
            ctx.info("bridge", &format!("usage limit: {account} is at its limit until {until} — keeping msg={} until then", msg.ts));
            self.hold(&account, until, msg.clone());
            self.limit_dm(&account, until, Some(&msg.channel));
            self.post(&msg.channel, root_ts, held_notice(&account, until), key);
            return true;
        }
        // Further away than a day (or not a request): refused as before
        let from_agent = msg.from_agent.as_ref();
        if from_agent.is_some_and(|o| matches!(o.kind, crate::chat::DeliveryKind::Ask | crate::chat::DeliveryKind::Task)) {
            self.ledger.track_from_agent(key, &msg.ts);
            self.tell_asker(key, "refused", "usage limit".into());
        }
        self.post(&msg.channel, root_ts, super::turn::limited_notice(until), key);
        true
    }

    /// Keeps `msg` for `account`, to be handed to Claude at `until` or as soon as its thread runs on
    /// another account that is not at its limit (`release_held`).
    pub(super) fn hold(&mut self, account: &str, until: u64, msg: InboundMsg) {
        self.load_held();
        let now = self.deps.clock.now_ms();
        self.accounts.held.push(Held { account: account.to_string(), until_ms: until, held_at_ms: now, msg });
        self.save_held();
    }

    fn load_held(&mut self) {
        if self.accounts.held_loaded {
            return;
        }
        self.accounts.held_loaded = true;
        let v = self.deps.dir.read_json_or(HELD_FILE, serde_json::json!([]));
        self.accounts.held = serde_json::from_value(v).unwrap_or_default();
    }

    fn save_held(&self) {
        let v = serde_json::to_value(&self.accounts.held).unwrap_or_default();
        if let Err(e) = self.deps.dir.write_json_atomic(HELD_FILE, &v) {
            LogCtx::default().error("bridge", &format!("{HELD_FILE} save failed: {e}"));
        }
    }

    /// From the tick: hands the kept requests whose account is back to Claude, each with a line in
    /// its thread. One still at its limit (the reset moved on) stays kept within the 24 hours.
    pub(super) async fn release_held(&mut self) {
        self.load_held();
        if self.accounts.held.is_empty() {
            return;
        }
        let now = self.deps.clock.now_ms();
        // Due at its account's reset, or as soon as its thread would run on another account that is
        // not at its limit (the channel switched). Not while the thread's conversation is still
        // running on the old account: it is stopped first, so the request starts on the new one
        let due: Vec<Held> = {
            let mut due = Vec::new();
            for h in std::mem::take(&mut self.accounts.held) {
                let root = h.msg.thread_ts.clone().unwrap_or_else(|| h.msg.ts.clone());
                let key = ThreadKey::new(&h.msg.channel, &root);
                let current = self.message_account(&h.msg.channel, &root);
                let moved = current != h.account && self.limit_of(&current) <= now;
                if (now >= h.until_ms || moved) && !self.accounts.switching.contains(&key) {
                    due.push(h);
                } else {
                    self.accounts.held.push(h);
                }
            }
            due
        };
        if due.is_empty() {
            return;
        }
        self.save_held();
        for mut h in due {
            let root_ts = h.msg.thread_ts.clone().unwrap_or_else(|| h.msg.ts.clone());
            let key = ThreadKey::new(&h.msg.channel, &root_ts);
            let ctx = LogCtx { session_id: None, thread_key: Some(key.clone()) };
            // The account it runs on now: the channel may have switched since it was kept
            let current = self.message_account(&h.msg.channel, &root_ts);
            let switched = current != h.account;
            if switched {
                ctx.info("bridge", &format!("usage limit: msg={} was kept for {}; its thread runs on {current} now", h.msg.ts, h.account));
                h.account = current.clone();
            }
            let until = self.limit_of(&h.account);
            if now < until {
                if until.saturating_sub(h.held_at_ms) <= HOLD_MAX_MS {
                    ctx.info("bridge", &format!("usage limit: {} is still at its limit — keeping msg={} until {until}", h.account, h.msg.ts));
                    h.until_ms = until;
                    self.accounts.held.push(h);
                    self.save_held();
                } else {
                    ctx.info("bridge", &format!("usage limit: {} is not back within a day — giving up msg={}", h.account, h.msg.ts));
                    let text = crate::bridge::thread_lang::scoped(&h.msg.channel, &root_ts, async { super::turn::limited_notice(until) }).await;
                    self.post(&h.msg.channel, &root_ts, text, &key);
                }
                continue;
            }
            ctx.info("bridge", &format!("usage limit: {} is back — handing msg={} to Claude", h.account, h.msg.ts));
            let text = crate::bridge::thread_lang::scoped(&h.msg.channel, &root_ts, async { if switched { switched_notice(&current) } else { released_notice() } }).await;
            self.post(&h.msg.channel, &root_ts, text, &key);
            self.accounts.releasing = Some(super::inbound::dedup_key(&h.msg));
            let msg = h.msg.clone();
            crate::bridge::thread_lang::scoped(&msg.channel, &root_ts, Box::pin(self.on_inbound(&msg))).await;
            self.accounts.releasing = None;
        }
    }

    /// Tells the Owner (DM) once per account and reset: which account stopped, where, and when it
    /// is back (T11).
    fn limit_dm(&mut self, name: &str, reset: u64, channel: Option<&str>) {
        if self.access.owner.is_empty() {
            return;
        }
        let told = self.accounts.dm_told.iter().any(|(n, r)| n == name && reset.abs_diff(*r) < 10 * 60_000);
        if told {
            return;
        }
        let channels = self.channels_on_account(name, channel);
        // No channel here uses it: nothing has stopped, so the Owner is not told. The usage watch
        // measures `default` on every machine, whether a channel uses it or not (seen 2026-12-11:
        // "default has stopped Claude" on two machines whose channels were on other accounts).
        // A request that arrives for it later is held at the gate, which tells the Owner then
        if channels.is_empty() {
            LogCtx::default().info("bridge", &format!("usage limit: {name} is at its limit until {reset}, but no channel here uses it — not telling the Owner"));
            return;
        }
        self.accounts.dm_told.insert((name.to_string(), reset));
        let channels: Vec<String> = channels.iter().map(|c| format!("<#{c}>")).collect();
        let email = self.accounts.emails.get(name).cloned().unwrap_or_default();
        // The Owner's DM is in the language they last wrote in (it is no thread's)
        let lang = crate::bridge::thread_lang::person(&self.access.owner);
        let text = crate::i18n::with(lang, || limit_dm_text(&self.machine_name, name, &email, &channels, reset));
        LogCtx::default().info("bridge", &format!("usage limit: telling the Owner {name} is at its limit until {reset}"));
        let (slack, owner) = (self.deps.slack.clone(), self.access.owner.clone());
        tokio::spawn(async move {
            match slack.open_dm(&owner).await {
                Ok(dm) => {
                    if let Err(e) = slack.post_message_no_unfurl(&dm, &text, None).await {
                        LogCtx::default().error("bridge", &format!("usage limit: the Owner's DM failed: {e}"));
                    }
                }
                Err(e) => LogCtx::default().error("bridge", &format!("usage limit: could not open the Owner's DM: {e}")),
            }
        });
    }

    /// The channels here that account `name`'s limit stops: `seen` (where the limit was met), the
    /// channels whose live conversation runs on it (what it really runs on, not the thread's record,
    /// which an older thread leaves empty = `default`), and the channels on this machine that chose
    /// it. Sorted, without DMs.
    fn channels_on_account(&self, name: &str, seen: Option<&str>) -> Vec<String> {
        let live = self
            .threads
            .entries
            .iter()
            .filter(|(_, e)| e.agent_id.is_some())
            .filter(|(root, e)| self.account_running_or_recorded(root, e) == name)
            .filter_map(|(_, e)| e.channel_id.clone());
        let chosen = self
            .accounts
            .map
            .iter()
            .filter(|(_, v)| v["machine"].as_str() == Some(self.machine_name.as_str()) && v["name"].as_str() == Some(name))
            .map(|(c, _)| c.clone());
        let mut channels: Vec<String> = live
            .chain(chosen)
            .chain(seen.map(str::to_string))
            .filter(|c| c.starts_with('C') || c.starts_with('G'))
            .collect();
        channels.sort();
        channels.dedup();
        channels
    }

    /// The account thread `root`'s conversation runs on, as far as it can be told: what it really
    /// runs on when its config folder is known (read from the process, or recorded at its start),
    /// else the account on the thread's record. Without a folder, [`Bridge::running_account`]
    /// reads "no folder" as `default`'s, which a machine that cannot read a process's environment
    /// (Windows, macOS) gets for every thread started without one recorded — seen 2026-12-11:
    /// 101 of nucbox's `personal` threads counted as `default`'s.
    fn account_running_or_recorded(&self, root: &str, e: &crate::bridge::state::ThreadEntry) -> String {
        let read = e.agent_id.as_deref().and_then(|sid| {
            let window = crate::agent::SessionId::from(sid.to_string()).window_name();
            let pid = self.deps.agent.pid_of(self.workers.window_of(sid).as_deref(), &window)?;
            self.deps.agent.config_dir_of(pid)
        });
        if read.is_none() && e.config_dir.is_none() {
            return e.account.clone().unwrap_or_else(|| accounts::DEFAULT.to_string());
        }
        self.running_account(root)
    }

    /// The accounts other than `default` that conversations here use or will use: the ones the
    /// channels on this machine chose, and the ones live conversations started on. Only those that
    /// are here and signed in.
    fn accounts_in_use(&self) -> Vec<(String, String)> {
        let mut names: Vec<String> = self
            .accounts
            .map
            .values()
            .filter(|v| v["machine"].as_str() == Some(self.machine_name.as_str()))
            .filter_map(|v| v["name"].as_str().map(str::to_string))
            .chain(self.threads.entries.values().filter(|e| e.agent_id.is_some()).filter_map(|e| e.account.clone()))
            .filter(|n| n != accounts::DEFAULT)
            .collect();
        names.sort();
        names.dedup();
        names
            .into_iter()
            .filter_map(|n| match self.account_choice(&n) {
                accounts::Choice::Folder(d) => Some((n, d.to_string_lossy().into_owned())),
                _ => None,
            })
            .collect()
    }

    /// Measures the usage of each account in use (other than `default`, which the machine's own
    /// watch measures), every hour — every 15 minutes while it is at its limit.
    pub(super) fn account_usage_kick(&mut self) {
        if self.access.owner.is_empty() || self.usage_polled_at_ms == 0 {
            return;
        }
        let now = self.deps.clock.now_ms();
        for (name, dir) in self.accounts_in_use() {
            let every = if self.limit_of(&name) > now {
                crate::bridge::command::UsageWatch::POLL_AT_RISK_MS
            } else {
                crate::bridge::command::UsageWatch::POLL_MS
            };
            let last = self.accounts.usage_polled.get(&name).copied().unwrap_or(0);
            if last != 0 && now.saturating_sub(last) < every {
                continue;
            }
            self.accounts.usage_polled.insert(name.clone(), now);
            let (agent, tx) = (self.deps.agent.clone(), self.probe_tx.clone());
            tokio::spawn(async move {
                let out = agent.probe_as(agent.usage_argv(), crate::bridge::Host::home(), Some(dir)).await;
                let _ = tx.send(ProbeDone::AccountUsage(name, out)).await;
            });
        }
    }

    /// Checks each account's sign-in every 12 hours (`default`'s once `login` made it). One found
    /// signed out stops being used, and the Owner hears once (T14).
    pub(super) fn account_sign_in_kick(&mut self) {
        let now = self.deps.clock.now_ms();
        if self.access.owner.is_empty()
            || self.usage_polled_at_ms == 0
            || (self.accounts.sign_in_checked_at != 0 && now.saturating_sub(self.accounts.sign_in_checked_at) < SIGN_IN_EVERY_MS)
        {
            return;
        }
        self.accounts.sign_in_checked_at = now;
        let (state, owner) = (self.deps.dir.path().to_path_buf(), self.access.owner.clone());
        for name in accounts::names(&state, &owner) {
            let dir = accounts::folder(&state, &owner, &name);
            if !accounts::holds_sign_in(&dir) {
                continue;
            }
            let (agent, tx) = (self.deps.agent.clone(), self.probe_tx.clone());
            tokio::spawn(async move {
                let a = agent.auth_status(Some(dir.to_string_lossy().into_owned())).await;
                let _ = tx.send(ProbeDone::AccountSignIn(name, a)).await;
            });
        }
    }

    pub(super) async fn on_account_sign_in(&mut self, name: String, a: Option<crate::agent::AuthStatus>) {
        let Some(a) = a else { return };
        let was_out = self.accounts.signed_out.contains(&name);
        self.on_account_signed_in(&name, a.logged_in, a.email.clone());
        if a.logged_in || was_out {
            return;
        }
        LogCtx::default().info("bridge", &format!("sign-in watch: account {name} is signed out"));
        let email = self.accounts.emails.get(&name).cloned().unwrap_or_default();
        let lang = crate::bridge::thread_lang::person(&self.access.owner);
        let text = crate::i18n::with(lang, || signed_out_dm_text(&self.machine_name, &name, &email));
        self.post_owner_dm(&text).await;
    }

    async fn post_owner_dm(&self, text: &str) {
        if self.access.owner.is_empty() {
            return;
        }
        match self.deps.slack.open_dm(&self.access.owner).await {
            Ok(dm) => {
                if let Err(e) = self.deps.slack.post_message_no_unfurl(&dm, text, None).await {
                    LogCtx::default().error("bridge", &format!("the Owner's DM failed: {e}"));
                }
            }
            Err(e) => LogCtx::default().error("bridge", &format!("could not open the Owner's DM: {e}")),
        }
    }
}

/// The time an account comes back, with its zone's short name: `12/8 15:00 JST`. Rounded up to the
/// next 5 minutes: Claude Code names a reset to the minute (`2:59pm`), and it reads as "around".
/// A reset time up to the next 5 minutes: Claude Code names one minute before the hour
/// (`11:59`) for a limit that comes back on the hour.
pub fn round_up(ms: u64) -> u64 {
    const STEP: u64 = 5 * 60_000;
    ms.div_ceil(STEP) * STEP
}

pub fn when(ms: u64) -> String {
    let ms = round_up(ms);
    format!("{} {}", crate::clock::WallClock::here(ms).format("%-m/%-d %H:%M"), crate::clock::zone_abbrev_at(ms))
}

/// The thread is told its request is kept for the reset (T12).
pub fn held_notice(name: &str, until: u64) -> String {
    let at = when(until);
    crate::t!(
        "⏸️ `{name}` has reached its Claude Code usage limit. This request is kept and will be passed to Claude around {at}.",
        "⏸️ `{name}` が Claude Code の利用上限に達しています。この依頼は預かり、{at} ごろに Claude に渡します。"
    )
}

/// The thread is told the kept request went to Claude (T13).
pub fn released_notice() -> String {
    crate::t!(
        "▶️ Claude Code can be used again, so the request kept here has been passed to Claude.",
        "▶️ Claude Code が使えるようになったので、預かっていた依頼を Claude に渡しました。"
    )
}

/// The thread is told the kept request went to Claude on the account its channel switched to.
pub fn switched_notice(name: &str) -> String {
    crate::t!(
        "▶️ This channel now uses `{name}`, so the request kept here has been passed to Claude on `{name}`.",
        "▶️ このチャンネルが `{name}` に切り替わったので、預かっていた依頼を `{name}` の Claude に渡しました。"
    )
}

/// The Owner's DM when an account reaches its limit (T11).
pub(super) fn limit_dm_text(machine: &str, name: &str, email: &str, channels: &[String], reset: u64) -> String {
    let at = when(reset);
    let who = if email.is_empty() { String::new() } else { format!(" ({email})") };
    let who_ja = if email.is_empty() { String::new() } else { format!("({email})") };
    // Always names the stopped channels: `limit_dm` does not send it without one
    let (en, ja) = (channels.join(", "), channels.join("・"));
    crate::t!(
        "`{name}`{who} on {machine} has reached its usage limit, so Claude in {en} has stopped. It comes back around {at}. Requests that arrive until then will be passed to Claude at that time.",
        "{machine} の `{name}`{who_ja}が利用上限に達し、{ja} の Claude が止まっています。戻るのは {at} ごろです。それまでに届いた依頼は、その時刻に Claude に渡します。"
    )
}

/// The Owner's DM when an account's sign-in has expired (T14).
pub(super) fn signed_out_dm_text(machine: &str, name: &str, email: &str) -> String {
    let who = if email.is_empty() { String::new() } else { format!(" ({email})") };
    let who_ja = if email.is_empty() { String::new() } else { format!("({email})") };
    crate::t!(
        "The sign-in of `{name}`{who} on {machine} has expired. Send `login {name}` in a channel {machine} handles to sign in again.",
        "{machine} の `{name}`{who_ja}のサインインが切れています。{machine} が受け持つチャンネルで `login {name}` と送ると、サインインし直せます。"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_japanese_notices_say_jst() {
        crate::clock::set_owner_zone("Asia/Tokyo");
        let reset = 1_796_709_600_000u64; // 2026-12-08T06:00:00Z = 15:00 JST
        let ja = crate::i18n::with(crate::i18n::Lang::Ja, || held_notice("acc-jp", reset));
        assert!(ja.contains("12/8 15:00 JST ごろに Claude に渡します"), "{ja}");
        let en = crate::i18n::with(crate::i18n::Lang::En, || held_notice("acc-jp", reset));
        assert!(en.contains("around 12/8 15:00 JST."), "{en}");
        let dm = crate::i18n::with(crate::i18n::Lang::Ja, || limit_dm_text("dock", "acc-jp", "a@b.c", &["<#C1>".into(), "<#C2>".into()], reset));
        assert!(dm.contains("dock の `acc-jp`(a@b.c)が利用上限に達し、<#C1>・<#C2> の Claude が止まっています。戻るのは 12/8 15:00 JST ごろです。"), "{dm}");
    }
}
