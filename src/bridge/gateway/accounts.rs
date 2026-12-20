//! Which Claude Code account each channel's new conversations use (`account <name>`).
//!
//! **The gateway keeps the choices**, because only it sees every channel's topic: a channel tagged
//! `role=lead team=<t>` passes its choice on to the channels tagged `role=repo team=<t>`, wherever
//! they run, unless a repo channel chose its own. Each machine reads the result
//! ([`link::LinkFrame::ReadAccounts`]) and maps a name to its own folder (`crate::accounts`).
//!
//! The choices live in `channel-accounts.json`, not `access.json`: that file has two writers on the
//! gateway, and a stale copy saved by one has rolled back the other before.

use super::{Fleet, link, rlog};
use std::collections::BTreeMap;

const FILE: &str = "channel-accounts.json";
/// How long the channels' topics are trusted before Slack is read again.
const TOPICS_TTL_MS: u64 = 10 * 60_000;

/// One channel the bot is in, as far as account choices care.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelRow {
    pub id: String,
    pub name: String,
    pub topic: String,
    /// Slack's "description". The tags may sit here as well as in the topic: agentgw writes the
    /// topic itself (`topics`), and they move here.
    pub purpose: String,
}

impl ChannelRow {
    /// The value of tag `key=` in the topic (`role=lead team=ops` → `team` → `ops`), lowercased.
    pub fn tag(&self, key: &str) -> Option<String> {
        self.topic.split_whitespace().chain(self.purpose.split_whitespace()).find_map(|w| {
            let (k, v) = w.split_once('=')?;
            (k.eq_ignore_ascii_case(key) && !v.is_empty()).then(|| v.to_ascii_lowercase())
        })
    }
}

/// The choices in effect: for each channel whose new conversations use an account other than
/// `default`, `{"name", "from", "from_name", "channel_name", "machine"}` — `from` is the Lead's
/// channel when the choice came from it, else empty. A channel that chose `default` itself is left
/// out like one that chose nothing (its own choice wins over its Lead's).
pub fn effective(
    rows: &[ChannelRow],
    chosen: &BTreeMap<String, String>,
    machine_of: &dyn Fn(&str) -> String,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    for row in rows {
        let own = chosen.get(&row.id).map(|n| (n.clone(), None));
        let inherited = || {
            if row.tag("role").as_deref() != Some("repo") {
                return None;
            }
            let team = row.tag("team")?;
            rows.iter()
                .filter(|l| l.id != row.id && l.tag("role").as_deref() == Some("lead") && l.tag("team").as_deref() == Some(team.as_str()))
                .find_map(|l| chosen.get(&l.id).map(|n| (n.clone(), Some(l))))
        };
        let Some((name, from)) = own.or_else(inherited) else { continue };
        if name == crate::accounts::DEFAULT {
            continue;
        }
        out.insert(
            row.id.clone(),
            serde_json::json!({
                "name": name,
                "from": from.map(|l| l.id.clone()).unwrap_or_default(),
                "from_name": from.map(|l| l.name.clone()).unwrap_or_default(),
                "channel_name": row.name,
                "machine": machine_of(&row.id),
            }),
        );
    }
    out
}

// ── Which account each channel uses, and how many conversations run in it ─────────────────────

/// One channel in the list of which account each channel uses (`route`'s answer, or the
/// channel's topic — how it is shown is decided elsewhere).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelUse {
    pub channel: String,
    /// The machine its work runs on (the gateway when none is assigned).
    pub machine: String,
    pub online: bool,
    /// Its folder on that machine: its own, else the machine's home. `None` = not known yet.
    pub folder: Option<String>,
    /// The account its new conversations use (`default` when none was chosen).
    pub account: String,
    /// The Lead channel's name when the account came from it.
    pub account_from: Option<String>,
    /// Conversations running in it now. `None` = its machine did not say (offline, too old to
    /// know the question, or no answer in time) — not the same as none running.
    pub active: Option<u64>,
    /// The accounts those conversations are on, with how many on each. Differs from `account`
    /// only for a conversation the switch has not restarted yet.
    pub running_on: BTreeMap<String, u64>,
    /// Its purpose (Slack's "description") as Slack has it now. Empty when not read.
    pub purpose: String,
    /// Its topic as last read from Slack (up to 10 minutes old). Empty when not read.
    pub topic: String,
    /// Its name in Slack, without `#`. Empty when not read.
    pub name: String,
    /// Archived in Slack. Left out of `channel`, and marked in `channel -a`.
    pub archived: bool,
    /// Deleted in Slack (`channel_not_found`). Left out of both lists.
    pub gone: bool,
    /// A private channel the Owner is not in: Slack shows its link to them as "private channel",
    /// so the line adds its name.
    pub hidden: bool,
}

/// The answer to `channel` (Slack mrkdwn, one post): a bold line for each machine — the gateway's
/// machine first, then the others by name — and under it a line for each account its channels use,
/// indented one step (the Owner, 2026-12-20: "アカウントはインデントして"), by name with `default`
/// (no account chosen) last. Under each account, indented one more step, its channels by name: the
/// channel's link and its folder, then `from #lead` when the account came from a Lead channel and
/// `*2* sessions` when some conversations run. An offline machine says so on its own line. `home`
/// is the gateway's own home folder, shown as `~`.
/// Archived channels are left out unless `all` (`channel -a`), which marks them `(Archived)`.
/// Deleted channels are left out of both.
/// No table: Slack's table block folds every row past the eighth, and a code block loses the links.
/// The indent is the ideographic space: Slack keeps it at the start of a line (only the first line
/// of a post loses its leading spaces, and that line is a machine's).
pub fn channels_list(uses: &[ChannelUse], self_id: &str, home: Option<&str>, all: bool) -> String {
    const STEP: &str = "\u{3000}";
    let uses: Vec<&ChannelUse> = uses.iter().filter(|u| !u.gone).collect();
    let all_uses = uses.len();
    let uses: Vec<&ChannelUse> = uses.into_iter().filter(|u| all || !u.archived).collect();
    let mut machines: Vec<&str> = Vec::new();
    for u in &uses {
        if !machines.contains(&u.machine.as_str()) {
            machines.push(&u.machine);
        }
    }
    machines.sort_by_key(|m| (*m != self_id, m.to_string()));
    // No heading line ("Channels — 21 …"): the Owner had it taken out (2026-12-07)
    let mut out: Vec<String> = Vec::new();
    for machine in machines {
        let mut here: Vec<&ChannelUse> = uses.iter().copied().filter(|u| u.machine == machine).collect();
        here.sort_by_key(|u| {
            let name = if u.name.is_empty() { u.channel.clone() } else { u.name.clone() };
            (u.account == crate::accounts::DEFAULT, u.account.clone(), name)
        });
        let count = here.len();
        let online = here.iter().all(|u| u.online);
        if !out.is_empty() {
            out.push(String::new());
        }
        out.push(if online {
            format!("*{machine}*　{count}")
        } else {
            let offline = crate::t!("offline", "オフライン");
            format!("*{machine}*　{count}　:red_circle: {offline}")
        });
        let mut account: Option<&str> = None;
        for u in &here {
            if account != Some(u.account.as_str()) {
                account = Some(&u.account);
                let n = here.iter().filter(|o| o.account == u.account).count();
                // The item name stays English in every thread: the Owner's answer (2026-12-06)
                out.push(format!("{STEP}account: *{}*　{n}", u.account));
            }
            let folder = match u.folder.as_deref().filter(|p| !p.is_empty()) {
                Some(p) if u.machine == self_id => format!("`{}`", home_as_tilde(p, home)),
                Some(p) => format!("`{p}`"),
                None => crate::t!("folder unknown", "フォルダ不明"),
            };
            let mut tail: Vec<String> = Vec::new();
            if let Some(f) = &u.account_from {
                tail.push(format!("from #{f}"));
            }
            // An offline machine can't count its conversations: its machine line says offline
            match u.active {
                _ if !u.online => {}
                Some(0) => {}
                Some(1) => tail.push("*1* session".to_string()),
                Some(k) => tail.push(format!("*{k}* sessions")),
                None => tail.push("sessions: *unknown*".to_string()),
            }
            let mut line = format!("{STEP}{STEP}• {}", super::place_name(&u.channel));
            if u.hidden && !u.name.is_empty() {
                line.push_str(&format!(" #{}", u.name));
            }
            if u.archived {
                line.push(' ');
                line.push_str(&crate::t!("(Archived)", "(アーカイブ済み)"));
            }
            line.push_str(&format!("　{folder}"));
            if !tail.is_empty() {
                line.push_str("    ");
                line.push_str(&tail.join(" / "));
            }
            out.push(line);
        }
    }
    if out.is_empty() {
        // Slack refuses an empty post
        return if uses.len() < all_uses {
            crate::t!(
                "Every channel is archived. `channel -a` shows them.",
                "どのチャンネルもアーカイブ済みです。`channel -a` で出せます。"
            )
        } else {
            crate::t!("No channels yet.", "チャンネルはまだありません。")
        };
    }
    out.join("\n")
}

/// A folder inside `home` with `home` written as `~`; any other folder as it is.
pub fn home_as_tilde(p: &str, home: Option<&str>) -> String {
    match home.map(|h| h.trim_end_matches('/')).filter(|h| !h.is_empty()) {
        Some(h) if p == h => "~".to_string(),
        Some(h) => match p.strip_prefix(h).filter(|rest| rest.starts_with('/')) {
            Some(rest) => format!("~{rest}"),
            None => p.to_string(),
        },
        None => p.to_string(),
    }
}

/// A machine's answer to [`link::LinkFrame::ReadLive`]: for each channel with a conversation
/// running, how many and on which accounts — `{"channels": {<id>: {"active": n, "accounts": {<name>: n}}}}`.
/// `alive(session_id)` says whether that conversation's process is running (the real thing, not the record).
pub fn live_counts(threads: &crate::bridge::state::Threads, alive: &dyn Fn(&str) -> bool) -> serde_json::Value {
    let mut out: BTreeMap<String, (u64, BTreeMap<String, u64>)> = BTreeMap::new();
    for e in threads.entries.values() {
        let (Some(channel), Some(sid)) = (e.channel_id.as_deref(), e.agent_id.as_deref()) else { continue };
        if !alive(sid) {
            continue;
        }
        let account = e.account.clone().unwrap_or_else(|| crate::accounts::DEFAULT.to_string());
        let row = out.entry(channel.to_string()).or_default();
        row.0 += 1;
        *row.1.entry(account).or_default() += 1;
    }
    let channels: serde_json::Map<String, serde_json::Value> = out
        .into_iter()
        .map(|(ch, (n, accounts))| (ch, serde_json::json!({"active": n, "accounts": accounts})))
        .collect();
    serde_json::json!({"channels": channels})
}

/// Every channel the gateway knows (assigned, or the bot is in it), in id order, with its machine,
/// folder, account and running conversations. A pure function: `live` is each machine's
/// [`live_counts`] answer, and a machine missing from it did not answer.
pub fn channel_uses(
    access: &crate::bridge::state::Access,
    connected: &[String],
    self_id: &str,
    homes: &std::collections::HashMap<String, String>,
    in_slack: &[String],
    effective: &serde_json::Map<String, serde_json::Value>,
    live: &std::collections::HashMap<String, serde_json::Value>,
) -> Vec<ChannelUse> {
    let mut ids: Vec<&str> = access.routes.keys().map(String::as_str).collect();
    for ch in in_slack {
        if !ids.contains(&ch.as_str()) {
            ids.push(ch);
        }
    }
    ids.sort();
    ids.dedup();
    ids.into_iter()
        .map(|ch| {
            let route = access.routes.get(ch);
            let machine = route.and_then(|r| r.bridge.clone()).unwrap_or_else(|| self_id.to_string());
            let folder = route
                .and_then(|r| r.repo_path.clone())
                .filter(|p| !p.is_empty())
                .or_else(|| homes.get(&machine).cloned());
            let chosen = effective.get(ch);
            let account = chosen
                .and_then(|v| v["name"].as_str())
                .unwrap_or(crate::accounts::DEFAULT)
                .to_string();
            let account_from = chosen
                .and_then(|v| v["from_name"].as_str())
                .filter(|n| !n.is_empty())
                .map(str::to_string);
            // A machine that answered and has nothing running here: 0, not unknown
            let said = live.get(&machine);
            let here = said.map(|v| &v["channels"][ch]);
            let active = said.map(|_| here.and_then(|v| v["active"].as_u64()).unwrap_or(0));
            let running_on = here
                .and_then(|v| v["accounts"].as_object())
                .map(|m| m.iter().filter_map(|(k, n)| Some((k.clone(), n.as_u64()?))).collect())
                .unwrap_or_default();
            ChannelUse {
                channel: ch.to_string(),
                online: super::is_here(&machine, self_id, connected),
                machine,
                folder,
                account,
                account_from,
                active,
                running_on,
                purpose: String::new(),
                topic: String::new(),
                name: String::new(),
                archived: false,
                gone: false,
                hidden: false,
            }
        })
        .collect()
}

impl Fleet {
    fn chosen_accounts(&self) -> BTreeMap<String, String> {
        let v = self.dir.read_json_or(FILE, serde_json::json!({}));
        serde_json::from_value(v["channels"].clone()).unwrap_or_default()
    }

    /// The channels the bot is in with their topics, read from Slack at most every 10 minutes
    /// (`force` reads now — after a choice changed, so a new Lead tag is seen at once).
    async fn channel_rows(&self, force: bool) -> Vec<ChannelRow> {
        let now = crate::clock::now_ms();
        {
            let cache = self.channel_rows.lock().await;
            if !force && cache.0 > 0 && now.saturating_sub(cache.0) < TOPICS_TTL_MS {
                return cache.1.clone();
            }
        }
        let channels = match self.api.bot_channels().await {
            Ok(c) => c,
            Err(e) => {
                rlog("info", &format!("accounts: could not list the channels: {e}"));
                return self.channel_rows.lock().await.1.clone();
            }
        };
        let mut reading = tokio::task::JoinSet::new();
        for (i, (id, _)) in channels.iter().enumerate() {
            let (api, id) = (self.api.clone(), id.clone());
            reading.spawn(async move { (i, api.channel_info(&id).await.ok()) });
        }
        let mut infos: Vec<Option<(String, String)>> = vec![None; channels.len()];
        while let Some(Ok((i, info))) = reading.join_next().await {
            infos[i] = info.map(|(_, topic, purpose)| (topic, purpose));
        }
        let rows: Vec<ChannelRow> = channels
            .into_iter()
            .zip(infos)
            .map(|((id, name), info)| {
                let (topic, purpose) = info.unwrap_or_default();
                ChannelRow { id, name, topic, purpose }
            })
            .collect();
        *self.channel_rows.lock().await = (now, rows.clone());
        rows
    }

    fn machine_of_channel(&self) -> impl Fn(&str) -> String + '_ {
        let access = self.access();
        move |id: &str| access.routes.get(id).and_then(|r| r.bridge.clone()).unwrap_or_else(|| self.self_id.clone())
    }

    /// The choices in effect ([`effective`]), as `{"channels": {...}}`.
    pub(crate) async fn read_accounts(&self) -> Result<serde_json::Value, String> {
        let rows = self.channel_rows(false).await;
        let machine_of = self.machine_of_channel();
        let copy = self.copy_file();
        Ok(serde_json::json!({
            "channels": effective(&rows, &self.chosen_accounts(), &machine_of),
            // When a conversation started on another account is copied without asking
            "copy": copy["mode"].clone(),
            "copy_ok": copy["allowed"].clone(),
        }))
    }

    /// `account-copy.json`: its own file, so `account` does not write over it.
    fn copy_file(&self) -> serde_json::Value {
        self.dir.read_json_or(crate::accounts::COPY_FILE, serde_json::json!({}))
    }

    fn write_copy_file(&self, v: &serde_json::Value) -> Result<serde_json::Value, String> {
        let file = crate::accounts::COPY_FILE;
        self.dir.write_json_atomic(file, v).map_err(|e| format!("{file}: {e}"))?;
        Ok(serde_json::json!({}))
    }

    /// The Owner allowed copying conversations in `channel` to `target` (pressed Continue on
    /// Claude Code's question).
    pub(crate) async fn allow_copy(&self, channel: &str, target: &str) -> Result<serde_json::Value, String> {
        let mut v = self.copy_file();
        if !v.is_object() {
            v = serde_json::json!({});
        }
        if !v["allowed"].is_object() {
            v["allowed"] = serde_json::json!({});
        }
        if !v["allowed"][channel].is_object() {
            v["allowed"][channel] = serde_json::json!({});
        }
        v["allowed"][channel][target] = crate::clock::iso8601(crate::clock::now_ms()).into();
        rlog("info", &format!("accounts: copying conversations in {channel} to {target} is allowed"));
        self.write_copy_file(&v)
    }

    /// `account-change <setting>`.
    pub(crate) async fn set_copy_mode(&self, mode: &str) -> Result<serde_json::Value, String> {
        let mode = crate::accounts::CopyMode::parse(mode).ok_or_else(|| format!("not a setting: {mode}"))?;
        let mut v = self.copy_file();
        if !v.is_object() {
            v = serde_json::json!({});
        }
        v["mode"] = mode.as_str().into();
        rlog("info", &format!("accounts: account-change is now {}", mode.as_str()));
        self.write_copy_file(&v)
    }

    /// [`channel_uses`] with what only the gateway can gather: the channels and their accounts,
    /// and each online machine's running conversations, asked of all of them at once (a machine
    /// that does not answer within 5 seconds counts as not saying).
    pub(crate) async fn read_channel_uses(self: &std::sync::Arc<Self>) -> Vec<ChannelUse> {
        let rows = self.channel_rows(false).await;
        let in_slack: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        let effective = {
            let machine_of = self.machine_of_channel();
            effective(&rows, &self.chosen_accounts(), &machine_of)
        };
        let access = self.access();
        let connected = self.links.connected();
        let mut machines: Vec<String> = connected.clone();
        machines.push(self.self_id.clone());
        machines.sort();
        machines.dedup();
        let mut asking = tokio::task::JoinSet::new();
        for m in machines {
            let fleet = self.clone();
            asking.spawn(async move {
                let start = std::time::Instant::now();
                // This machine's own: counted right here, not asked through its own queues
                let got = match (&fleet.live_here, m == fleet.self_id) {
                    (Some(count), true) => {
                        let count = count.clone();
                        tokio::task::spawn_blocking(move || count()).await.ok()
                    }
                    _ => fleet.read_on(&m, |req_id| link::LinkFrame::ReadLive { req_id }).await,
                };
                (m, got, start.elapsed().as_millis())
            });
        }
        let mut live = std::collections::HashMap::new();
        while let Some(Ok((m, got, ms))) = asking.join_next().await {
            match got {
                Some(v) if v["channels"].is_object() => {
                    live.insert(m, v);
                }
                _ => rlog("info", &format!("accounts: {m} did not say which conversations run (waited {ms} ms)")),
            }
        }
        let mut uses = channel_uses(&access, &connected, &self.self_id, &self.homes().await, &in_slack, &effective, &live);
        for u in &mut uses {
            if let Some(r) = rows.iter().find(|r| r.id == u.channel) {
                u.purpose = r.purpose.clone();
                u.topic = r.topic.clone();
                u.name = r.name.clone();
            }
        }
        uses
    }

    /// [`Self::read_channel_uses`] with each channel's state asked of Slack now, for `channel`.
    /// Not for the topic rounds: that is a read per channel, and they run every minute.
    pub(crate) async fn read_channel_list(self: &std::sync::Arc<Self>) -> Vec<ChannelUse> {
        let mut uses = self.read_channel_uses().await;
        // Ask Slack about every channel now: the bot's list leaves archived channels out, a channel
        // kept only by its route may be archived or deleted, and the list above can be 10 minutes
        // old. A private channel is also asked whether the Owner is in it (a DM is none of these)
        let owner = self.owner();
        let mut asking = tokio::task::JoinSet::new();
        for (i, u) in uses.iter().enumerate() {
            if crate::chat::slack::SlackId::is_dm(&u.channel) {
                continue;
            }
            let (api, ch, owner) = (self.api.clone(), u.channel.clone(), owner.clone());
            asking.spawn(async move {
                let state = api.channel_state(&ch).await;
                let hidden = match (state, owner) {
                    (crate::chat::ChannelState::Open { private: true }, Some(o)) => {
                        api.channel_has_member(&ch, &o).await == Some(false)
                    }
                    _ => false,
                };
                (i, state, hidden)
            });
        }
        let mut gone = 0;
        while let Some(Ok((i, state, hidden))) = asking.join_next().await {
            use crate::chat::ChannelState as S;
            uses[i].archived = state == S::Archived;
            uses[i].gone = state == S::Gone;
            uses[i].hidden = hidden;
            gone += usize::from(state == S::Gone);
        }
        // A deleted channel's route is dropped by the daily sweep; seen here, drop it now
        if gone > 0 {
            let fleet = self.clone();
            tokio::spawn(async move {
                fleet.drop_gone_channels().await;
            });
        }
        uses
    }

    /// `account <name>` in `channel`: remember it. Answers with what the machine needs to say what
    /// it changed: the channel's name, role and team.
    pub(crate) async fn set_account(&self, channel: &str, name: &str) -> Result<serde_json::Value, String> {
        if !crate::accounts::valid_name(name) {
            return Err(format!("not an account name: {name}"));
        }
        let mut chosen = self.chosen_accounts();
        chosen.insert(channel.to_string(), name.to_string());
        self.dir
            .write_json_atomic(FILE, &serde_json::json!({"channels": chosen}))
            .map_err(|e| format!("{FILE}: {e}"))?;
        rlog("info", &format!("accounts: {channel} now uses {name}"));
        let rows = self.channel_rows(true).await;
        let row = rows.iter().find(|r| r.id == channel).cloned().unwrap_or_default();
        Ok(serde_json::json!({
            "channel_name": row.name,
            "role": row.tag("role").unwrap_or_default(),
            "team": row.tag("team").unwrap_or_default(),
        }))
    }

    /// The two requests machines send about accounts, answered the way every ask is.
    pub(crate) fn on_account_frame(self: &std::sync::Arc<Self>, machine: &str, frame: link::LinkFrame) {
        let (fleet, machine) = (self.clone(), machine.to_string());
        tokio::spawn(async move {
            let (req_id, result) = match frame {
                link::LinkFrame::ReadAccounts { req_id } => (req_id, fleet.read_accounts().await),
                link::LinkFrame::SetAccount { req_id, channel, name } => (req_id, fleet.set_account(&channel, &name).await),
                link::LinkFrame::AllowCopy { req_id, channel, target } => (req_id, fleet.allow_copy(&channel, &target).await),
                link::LinkFrame::SetCopyMode { req_id, mode } => (req_id, fleet.set_copy_mode(&mode).await),
                _ => return,
            };
            if !fleet.send_frame(&machine, &link::LinkFrame::AskAnswer { req_id, result }).await {
                rlog("info", &format!("{machine}: could not return the accounts answer (link dropped)"));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, topic: &str) -> ChannelRow {
        ChannelRow { id: id.into(), name: format!("n{id}"), topic: topic.into(), purpose: String::new() }
    }

    #[test]
    fn a_lead_choice_reaches_its_teams_repo_channels_and_a_repo_choice_wins() {
        let rows = vec![
            row("L", "role=lead team=work linear=WORK"),
            row("R1", "role=repo team=work"),
            row("R2", "role=repo team=WORK something"),
            row("R3", "role=repo team=home"),
            row("X", ""),
        ];
        let mut chosen = BTreeMap::new();
        chosen.insert("L".to_string(), "acc-jp".to_string());
        chosen.insert("R2".to_string(), "default".to_string());
        chosen.insert("X".to_string(), "eu".to_string());
        let m = effective(&rows, &chosen, &|id| format!("m-{id}"));
        assert_eq!(m["L"]["name"], "acc-jp");
        assert_eq!(m["L"]["from"], "");
        assert_eq!(m["R1"]["name"], "acc-jp");
        assert_eq!(m["R1"]["from"], "L");
        assert_eq!(m["R1"]["from_name"], "nL");
        assert_eq!(m["R1"]["machine"], "m-R1");
        assert!(!m.contains_key("R2"), "its own default wins over the Lead's choice");
        assert!(!m.contains_key("R3"), "another team");
        assert_eq!(m["X"]["name"], "eu");
    }

    fn entry(channel: &str, sid: &str, account: Option<&str>) -> crate::bridge::state::ThreadEntry {
        crate::bridge::state::ThreadEntry {
            channel_id: Some(channel.into()),
            agent_id: Some(sid.into()),
            account: account.map(str::to_string),
            ..Default::default()
        }
    }

    /// Not a check: renders `channel`'s answer from real data, to post where people can read it.
    /// `target/channel-list-input.json` holds each channel's machine and folder; the gateway's own
    /// counts are taken here the way it takes them (its threads and one tmux window listing).
    /// Writes `target/channels-{ja,en}.txt`.
    /// `channel` and `channel -a` from this machine's real routes, through the same functions the
    /// gateway uses. Slack's side (the bot's channels, names, which are archived) is read beforehand
    /// into `target/channel-list-slack.json` (`in_slack`, `names`, `archived`, `gone`, `hidden`). Session counts: this machine's only, others as none.
    #[test]
    #[ignore]
    fn prints_the_channel_list_with_archived() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let slack: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("channel-list-slack.json")).unwrap()).unwrap();
        let strs = |v: &serde_json::Value| -> Vec<String> {
            v.as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect()
        };
        let in_slack = strs(&slack["in_slack"]);
        let archived = strs(&slack["archived"]);
        let gone = strs(&slack["gone"]);
        let hidden = strs(&slack["hidden"]);
        let home = std::env::var("HOME").unwrap();
        let dir = crate::state_dir::StateDir::at(std::path::Path::new(&home).join(".local/state/agentgw"));
        let access = crate::bridge::state::Access::load(&dir);
        let self_id = "dock";
        let connected: Vec<String> = access.machines.keys().cloned().collect();
        let threads = crate::bridge::state::Threads::load(&dir);
        let tmux = crate::agent::tmux::Tmux::real();
        let names: std::collections::HashSet<String> = tmux.rows().into_iter().map(|w| w.name).collect();
        let alive = |sid: &str| names.contains(&crate::agent::SessionId::from(sid.to_string()).window_name());
        let mut live = std::collections::HashMap::new();
        live.insert(self_id.to_string(), live_counts(&threads, &alive));
        for m in &connected {
            live.insert(m.clone(), serde_json::json!({"channels": {}}));
        }
        let mut homes = std::collections::HashMap::new();
        homes.insert(self_id.to_string(), home.clone());
        let chosen: BTreeMap<String, String> =
            serde_json::from_value(dir.read_json_or(FILE, serde_json::json!({}))["channels"].clone()).unwrap_or_default();
        let effective: serde_json::Map<String, serde_json::Value> =
            chosen.iter().map(|(k, v)| (k.clone(), serde_json::json!({"name": v}))).collect();
        let mut uses = channel_uses(&access, &connected, self_id, &homes, &in_slack, &effective, &live);
        for u in &mut uses {
            u.name = slack["names"][&u.channel].as_str().unwrap_or_default().to_string();
            u.archived = archived.contains(&u.channel);
            u.gone = gone.contains(&u.channel);
            u.hidden = hidden.contains(&u.channel);
        }
        for (lang, tag) in [(crate::i18n::Lang::Ja, "ja"), (crate::i18n::Lang::En, "en")] {
            for all in [false, true] {
                let text = crate::i18n::with(lang, || channels_list(&uses, self_id, Some(&home), all));
                let file = format!("channel-list-{tag}{}.txt", if all { "-a" } else { "" });
                std::fs::write(root.join(&file), &text).unwrap();
            }
            let agent = crate::agent::fake::FakeAgent::default();
            let help = crate::i18n::with(lang, || crate::bridge::command::bridge::help(true, &agent));
            let line = help.lines().find(|l| l.contains("channel [-a]")).unwrap_or_default().to_string();
            std::fs::write(root.join(format!("channel-help-{tag}.txt")), line).unwrap();
        }
    }

    #[test]
    #[ignore]
    fn prints_the_channel_list() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(root.join("channel-list-input.json")).unwrap()).unwrap();
        let home = std::env::var("HOME").unwrap();
        let dir = crate::state_dir::StateDir::at(std::path::Path::new(&home).join(".local/state/agentgw"));
        let threads = crate::bridge::state::Threads::load(&dir);
        let tmux = crate::agent::tmux::Tmux::real();
        let names: std::collections::HashSet<String> = tmux.rows().into_iter().map(|w| w.name).collect();
        let alive = |sid: &str| names.contains(&crate::agent::SessionId::from(sid.to_string()).window_name());
        let here = live_counts(&threads, &alive);
        let chosen: BTreeMap<String, String> =
            serde_json::from_value(dir.read_json_or(FILE, serde_json::json!({}))["channels"].clone()).unwrap_or_default();
        let uses: Vec<ChannelUse> = rows
            .iter()
            .map(|r| {
                let id = r["id"].as_str().unwrap().to_string();
                let machine = r["machine"].as_str().unwrap().to_string();
                let active = if machine == "dock" {
                    Some(here["channels"][&id]["active"].as_u64().unwrap_or(0))
                } else {
                    r["active"].as_u64()
                };
                ChannelUse {
                    name: r["name"].as_str().unwrap().into(),
                    online: r["online"].as_bool().unwrap(),
                    folder: r["folder"].as_str().map(str::to_string),
                    account: chosen.get(&id).cloned().unwrap_or_else(|| "default".into()),
                    account_from: None,
                    active,
                    running_on: Default::default(),
                    purpose: String::new(),
                    topic: String::new(),
                    archived: false,
                gone: false,
                hidden: false,
                    channel: id,
                    machine,
                }
            })
            .collect();
        for (lang, file) in [(crate::i18n::Lang::Ja, "channels-ja.txt"), (crate::i18n::Lang::En, "channels-en.txt")] {
            let text = crate::i18n::with(lang, || channels_list(&uses, "dock", Some(&home), false));
            std::fs::write(root.join(file), &text).unwrap();
            println!("{text}\n");
        }
    }

    /// An archived channel: out of `channel`, and marked in `channel -a` — in the thread's language.
    #[test]
    fn archived_channels_show_only_with_a_and_are_marked() {
        let u = |ch: &str, name: &str, archived: bool| ChannelUse {
            channel: ch.into(),
            name: name.into(),
            machine: "dock".into(),
            online: true,
            folder: Some(format!("/home/alice/{name}")),
            account: "default".into(),
            account_from: None,
            active: Some(0),
            running_on: Default::default(),
            purpose: String::new(),
            topic: String::new(),
            archived,
            gone: false,
            hidden: false,
        };
        let uses = vec![u("C1", "app", false), u("C2", "old", true)];
        let ja = |all| crate::i18n::with(crate::i18n::Lang::Ja, || channels_list(&uses, "dock", Some("/home/alice"), all));
        let en = |all| crate::i18n::with(crate::i18n::Lang::En, || channels_list(&uses, "dock", Some("/home/alice"), all));
        assert_eq!(ja(false), "*dock*　1\n　account: *default*　1\n　　• <#C1>　`~/app`");
        assert_eq!(en(false), ja(false));
        assert_eq!(ja(true), "*dock*　2\n　account: *default*　2\n　　• <#C1>　`~/app`\n　　• <#C2> (アーカイブ済み)　`~/old`");
        assert_eq!(en(true), "*dock*　2\n　account: *default*　2\n　　• <#C1>　`~/app`\n　　• <#C2> (Archived)　`~/old`");
        // A machine whose channels are all archived drops out of the plain list
        let only_old = vec![u("C2", "old", true)];
        let plain = crate::i18n::with(crate::i18n::Lang::En, || channels_list(&only_old, "dock", None, false));
        assert_eq!(plain, "Every channel is archived. `channel -a` shows them.");
    }

    /// A deleted channel is in neither list; a private channel the Owner is not in shows its name.
    #[test]
    fn deleted_channels_are_left_out_and_hidden_ones_named() {
        let u = |ch: &str, name: &str| ChannelUse {
            channel: ch.into(),
            name: name.into(),
            machine: "dock".into(),
            online: true,
            folder: Some(format!("/home/alice/{name}")),
            account: "default".into(),
            account_from: None,
            active: Some(0),
            running_on: Default::default(),
            purpose: String::new(),
            topic: String::new(),
            archived: false,
            gone: false,
            hidden: false,
        };
        let mut gone = u("C2", "old-test");
        gone.gone = true;
        let mut hidden = u("C3", "secret");
        hidden.hidden = true;
        let uses = vec![u("C1", "app"), gone, hidden];
        for all in [false, true] {
            let text = crate::i18n::with(crate::i18n::Lang::Ja, || channels_list(&uses, "dock", Some("/home/alice"), all));
            assert_eq!(text, "*dock*　2\n　account: *default*　2\n　　• <#C1>　`~/app`\n　　• <#C3> #secret　`~/secret`", "all={all}");
        }
    }

    /// `channel`: under each machine (the gateway first), the accounts indented one step (by name,
    /// `default` last), and under each account its channels indented one more step, by name.
    #[test]
    fn the_channel_list_groups_channels_under_their_machine_and_account() {
        let u = |ch: &str, name: &str, machine: &str, online: bool, active: Option<u64>, from: Option<&str>| ChannelUse {
            channel: ch.into(),
            name: name.into(),
            machine: machine.into(),
            online,
            folder: Some(if machine == "dock" { format!("/home/alice/{name}") } else { format!("/w/{name}") }),
            account: if from.is_some() { "acc-jp".into() } else { "default".into() },
            account_from: from.map(str::to_string),
            active,
            running_on: Default::default(),
            purpose: String::new(),
            topic: String::new(),
            archived: false,
            gone: false,
            hidden: false,
        };
        let mut own = u("C5", "agentgw", "dock", true, Some(2), None);
        own.account = "personal".into();
        let mut quiet = u("C6", "lead", "dock", true, Some(0), None);
        quiet.account = "personal".into();
        let mut work = u("C7", "work", "dock", true, None, None);
        work.account = "acc-eu".into();
        let mut win = u("C2", "beta", "win", false, None, None);
        win.account = "acc-jp".into();
        let uses = vec![
            u("C3", "zeta", "dock", true, Some(1), None),
            u("C1", "alpha", "pve", true, Some(0), Some("home-lab")),
            win,
            u("C4", "app", "dock", true, Some(0), None),
            own,
            quiet,
            work,
            u("C8", "dock-lan", "dock", true, Some(1), Some("home-lab")),
        ];
        let ja = crate::i18n::with(crate::i18n::Lang::Ja, || channels_list(&uses, "dock", Some("/home/alice"), false));
        assert_eq!(
            ja,
            "*dock*　6\n\
             　account: *acc-eu*　1\n\
             　　• <#C7>　`~/work`    sessions: *unknown*\n\
             　account: *acc-jp*　1\n\
             　　• <#C8>　`~/dock-lan`    from #home-lab / *1* session\n\
             　account: *personal*　2\n\
             　　• <#C5>　`~/agentgw`    *2* sessions\n\
             　　• <#C6>　`~/lead`\n\
             　account: *default*　2\n\
             　　• <#C4>　`~/app`\n\
             　　• <#C3>　`~/zeta`    *1* session\n\
             \n\
             *pve*　1\n\
             　account: *acc-jp*　1\n\
             　　• <#C1>　`/w/alpha`    from #home-lab\n\
             \n\
             *win*　1　:red_circle: オフライン\n\
             　account: *acc-jp*　1\n\
             　　• <#C2>　`/w/beta`"
        );
        // An English thread: only the offline mark changes
        let en = crate::i18n::with(crate::i18n::Lang::En, || channels_list(&uses, "dock", Some("/home/alice"), false));
        assert_eq!(en.replacen(":red_circle: offline", ":red_circle: オフライン", 1), ja);
        // No heading line above the first machine (the Owner, 2026-12-07), and the first line
        // has no indent (Slack drops the leading spaces of a post's first line)
        assert!(ja.starts_with("*dock*　6\n"), "{ja}");
        // Every channel is listed once
        for ch in ["C1", "C2", "C3", "C4", "C5", "C6", "C7", "C8"] {
            assert_eq!(ja.matches(&format!("<#{ch}>")).count(), 1, "{ch}");
        }
    }

    /// Only the gateway's own home is written as `~`; any other folder stays as it is.
    #[test]
    fn the_gateways_home_is_written_as_a_tilde() {
        assert_eq!(home_as_tilde("/home/alice/dev/app", Some("/home/alice")), "~/dev/app");
        assert_eq!(home_as_tilde("/home/alice", Some("/home/alice/")), "~");
        assert_eq!(home_as_tilde("/home/alicex/app", Some("/home/alice")), "/home/alicex/app");
        assert_eq!(home_as_tilde("/mnt/dev/agentgw", Some("/home/alice")), "/mnt/dev/agentgw");
        assert_eq!(home_as_tilde("/home/alice/app", None), "/home/alice/app");
    }

    /// Only conversations whose process runs are counted, per channel and per account; a thread
    /// with no agent recorded is not one.
    #[test]
    fn live_counts_count_running_conversations_per_channel_and_account() {
        let mut t = crate::bridge::state::Threads::default();
        t.entries.insert("1.0".into(), entry("C1", "s1", None));
        t.entries.insert("2.0".into(), entry("C1", "s2", Some("acc-jp")));
        t.entries.insert("3.0".into(), entry("C1", "s3", None));
        t.entries.insert("4.0".into(), entry("C2", "dead", None));
        t.entries.insert("5.0".into(), crate::bridge::state::ThreadEntry { channel_id: Some("C3".into()), ..Default::default() });
        let v = live_counts(&t, &|sid| sid != "dead");
        assert_eq!(
            v,
            serde_json::json!({"channels": {"C1": {"active": 3, "accounts": {"default": 2, "acc-jp": 1}}}})
        );
    }

    /// Each channel gets its machine, folder (its own, else the machine's home), account (chosen,
    /// inherited from its Lead, or default) and running conversations — 0 when its machine answered
    /// with nothing there, unknown when the machine did not answer.
    #[test]
    fn channel_uses_put_account_and_running_conversations_on_each_channel() {
        let mut access = crate::bridge::state::Access::default();
        for (ch, machine, path) in [("C1", "dock", Some("/srv/a")), ("C2", "pve", None), ("C3", "win", Some("C:\\x"))] {
            let r = access.routes.entry(ch.to_string()).or_default();
            r.bridge = Some(machine.to_string());
            r.repo_path = path.map(str::to_string);
        }
        let homes: std::collections::HashMap<String, String> =
            [("pve".to_string(), "/root".to_string()), ("dock".to_string(), "/home/t".to_string())].into();
        let mut effective = serde_json::Map::new();
        effective.insert("C1".into(), serde_json::json!({"name": "acc-jp", "from_name": ""}));
        effective.insert("C2".into(), serde_json::json!({"name": "acc-eu", "from_name": "cos-hq"}));
        let live: std::collections::HashMap<String, serde_json::Value> = [
            ("dock".to_string(), serde_json::json!({"channels": {"C1": {"active": 2, "accounts": {"acc-jp": 1, "default": 1}}}})),
            ("pve".to_string(), serde_json::json!({"channels": {}})),
        ]
        .into();
        let uses = channel_uses(&access, &["pve".into()], "dock", &homes, &["C1".into(), "C4".into()], &effective, &live);
        let ids: Vec<&str> = uses.iter().map(|u| u.channel.as_str()).collect();
        assert_eq!(ids, ["C1", "C2", "C3", "C4"]);
        let c1 = &uses[0];
        assert_eq!((c1.machine.as_str(), c1.online, c1.folder.as_deref()), ("dock", true, Some("/srv/a")));
        assert_eq!((c1.account.as_str(), c1.account_from.as_deref(), c1.active), ("acc-jp", None, Some(2)));
        assert_eq!(c1.running_on, [("acc-jp".to_string(), 1), ("default".to_string(), 1)].into());
        let c2 = &uses[1];
        assert_eq!((c2.folder.as_deref(), c2.account.as_str(), c2.account_from.as_deref()), (Some("/root"), "acc-eu", Some("cos-hq")));
        assert_eq!(c2.active, Some(0), "pve answered: nothing runs there");
        let c3 = &uses[2];
        assert_eq!((c3.online, c3.account.as_str(), c3.active), (false, "default", None), "win is offline: not known");
        let c4 = &uses[3];
        assert_eq!((c4.machine.as_str(), c4.folder.as_deref(), c4.active), ("dock", Some("/home/t"), Some(0)), "unassigned = the gateway");
    }

    #[test]
    fn tags_are_read_case_blind() {
        let r = row("A", "ROLE=Lead Team=Ops");
        assert_eq!(r.tag("role").as_deref(), Some("lead"));
        assert_eq!(r.tag("team").as_deref(), Some("ops"));
        assert_eq!(r.tag("linear"), None);
        let moved = ChannelRow { purpose: "The team's lead. role=lead team=ops".into(), ..row("B", "machine: dock") };
        assert_eq!(moved.tag("role").as_deref(), Some("lead"), "read from the purpose too");
    }
}
