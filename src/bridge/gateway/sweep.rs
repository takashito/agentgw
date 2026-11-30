//! Old asks close by themselves: **an ask nobody closed does not stay open for ever**.
//!
//! Every hour the gateway looks for the exchanges that a bulk `end_ask` (`idle_days`) would close —
//! owing no reply, nothing open below them owing one, asked that long ago and their agent still as
//! long — across every channel that asks, and closes them the same way: quietly (nothing is posted
//! in them, and no agent is woken; one still running is stopped), each marked so that a follow-up
//! opens it again.
//!
//! Switched by `AGENTGW_AUTO_CLOSE_ASKS` in the gateway's `.env`: `off` (the default — as before),
//! `observe` (nothing is closed; the asks that would be go to the log and `auto-closed-asks.jsonl`),
//! `on`. The age is `AGENTGW_AUTO_CLOSE_ASK_DAYS` (default 3, fractions allowed). Both are read at
//! each round, so changing them needs no restart. Every ask closed (or that would be) is written to
//! `auto-closed-asks.jsonl`, one line each.

use super::*;
use crate::bridge::gateway::perms::LeadMode as SweepMode;

const MODE_KEY: [&str; 1] = ["AGENTGW_AUTO_CLOSE_ASKS"];
const DAYS_KEY: [&str; 1] = ["AGENTGW_AUTO_CLOSE_ASK_DAYS"];
pub const DEFAULT_DAYS: f64 = 3.0;
const LOG_FILE: &str = "auto-closed-asks.jsonl";
/// How often the asks are looked at. A day-sized limit needs no finer step.
const ROUND: std::time::Duration = std::time::Duration::from_secs(3600);

/// The age setting, in ms: a number of days above 0, or the default.
pub fn idle_ms(v: Option<&str>) -> u64 {
    let days = v
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(DEFAULT_DAYS);
    (days * 86_400_000.0) as u64
}

impl Fleet {
    pub(crate) async fn drive_sweep(self: Arc<Self>) {
        let mut tick = tokio::time::interval(ROUND);
        loop {
            tick.tick().await;
            self.sweep_round(now_ms()).await;
        }
    }

    /// One round: find the idle asks, and close them (`on`) or only write them down (`observe`).
    /// Returns how many exchanges were closed (or would be).
    pub(crate) async fn sweep_round(self: &Arc<Self>, now: u64) -> usize {
        let mode = SweepMode::of(self.setting(&MODE_KEY).as_deref());
        if mode == SweepMode::Off {
            return 0;
        }
        let idle_ms = idle_ms(self.setting(&DAYS_KEY).as_deref());
        let (idle, skipped) = self.idle_asks(None, None, idle_ms, now).await;
        let on = mode == SweepMode::On;
        // An idle ask can sit below another: closing the upper one closes it too, so it is not closed twice
        let mut done: std::collections::HashSet<(String, String)> = Default::default();
        let mut stops = Vec::new();
        for (ch, ts, row) in &idle {
            if done.contains(&(ch.clone(), ts.clone())) {
                continue;
            }
            let closed: Vec<(String, String, String, String, String)> = if on {
                let tree = self.close_tree(ch, ts, Some(true), true).await;
                let out = tree.iter().map(|s| (s.channel.clone(), s.thread.clone(), s.from_channel.clone(), s.from_thread.clone(), s.title.clone())).collect();
                stops.extend(tree);
                out
            } else {
                vec![(ch.clone(), ts.clone(), row.channel.clone(), row.thread_ts.clone(), row.title.clone().unwrap_or_default())]
            };
            for (c, t, fc, ft, title) in closed {
                self.sweep_log(serde_json::json!({
                    "event": if on { "closed" } else { "would_close" },
                    "channel": c,
                    "thread_ts": t,
                    "from_channel": fc,
                    "from_thread": ft,
                    "title": title,
                    "idle_days": idle_ms as f64 / 86_400_000.0,
                }));
                done.insert((c, t));
            }
        }
        rlog(
            "info",
            &format!(
                "ask: auto close ({}) — {} idle for {}h, left open {skipped:?}",
                if on { "on: closed" } else { "observe: would close" },
                done.len(),
                idle_ms / 3_600_000,
            ),
        );
        self.send_stops_later(stops);
        done.len()
    }

    fn sweep_log(&self, line: serde_json::Value) {
        let mut out = serde_json::json!({"at": crate::clock::iso8601(now_ms())});
        if let (Some(o), Some(e)) = (out.as_object_mut(), line.as_object()) {
            for (k, v) in e {
                o.insert(k.clone(), v.clone());
            }
        }
        let path = self.dir.path().join(LOG_FILE);
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{out}\n").as_bytes()));
        if let Err(e) = written {
            rlog("error", &format!("ask: could not write {LOG_FILE}: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_age_is_days_above_zero_or_three() {
        assert_eq!(idle_ms(None), 3 * 86_400_000);
        assert_eq!(idle_ms(Some(" 7 ")), 7 * 86_400_000);
        assert_eq!(idle_ms(Some("0.5")), 43_200_000);
        for bad in ["0", "-1", "x", "", "NaN", "inf"] {
            assert_eq!(idle_ms(Some(bad)), 3 * 86_400_000, "{bad}");
        }
    }
}
