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
}

impl ChannelRow {
    /// The value of tag `key=` in the topic (`role=lead team=ops` → `team` → `ops`), lowercased.
    pub fn tag(&self, key: &str) -> Option<String> {
        self.topic.split_whitespace().find_map(|w| {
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
        let mut topics: Vec<Option<String>> = vec![None; channels.len()];
        while let Some(Ok((i, info))) = reading.join_next().await {
            topics[i] = info.map(|(_, topic, _)| topic);
        }
        let rows: Vec<ChannelRow> = channels
            .into_iter()
            .zip(topics)
            .map(|((id, name), topic)| ChannelRow { id, name, topic: topic.unwrap_or_default() })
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
        Ok(serde_json::json!({"channels": effective(&rows, &self.chosen_accounts(), &machine_of)}))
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
        ChannelRow { id: id.into(), name: format!("n{id}"), topic: topic.into() }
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
        chosen.insert("L".to_string(), "3dm-jp".to_string());
        chosen.insert("R2".to_string(), "default".to_string());
        chosen.insert("X".to_string(), "eu".to_string());
        let m = effective(&rows, &chosen, &|id| format!("m-{id}"));
        assert_eq!(m["L"]["name"], "3dm-jp");
        assert_eq!(m["L"]["from"], "");
        assert_eq!(m["R1"]["name"], "3dm-jp");
        assert_eq!(m["R1"]["from"], "L");
        assert_eq!(m["R1"]["from_name"], "nL");
        assert_eq!(m["R1"]["machine"], "m-R1");
        assert!(!m.contains_key("R2"), "its own default wins over the Lead's choice");
        assert!(!m.contains_key("R3"), "another team");
        assert_eq!(m["X"]["name"], "eu");
    }

    #[test]
    fn tags_are_read_case_blind() {
        let r = row("A", "ROLE=Lead Team=Ops");
        assert_eq!(r.tag("role").as_deref(), Some("lead"));
        assert_eq!(r.tag("team").as_deref(), Some("ops"));
        assert_eq!(r.tag("linear"), None);
    }
}
