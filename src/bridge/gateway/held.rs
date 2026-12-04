//! Requests from agents (`ask_channel`, new or a follow-up) for a machine, kept until that machine has
//! read them.
//!
//! A request for a machine that is offline is **held** instead of refused, and handed over when the
//! machine is back. A request sent to a machine that is connected stays here too until the machine
//! has read it: the gateway sends a numbered Ping after it, and the machine's Pong with that number
//! comes back only once the machine has read what came before it. A link can be dead for a while before
//! the gateway knows (a laptop that went to sleep), and a frame written into it is lost; so whatever
//! is not confirmed when the link goes is sent again on the next one. The machine drops a second copy
//! of the same message (its dedup on channel and ts).
//!
//! Given up after [`crate::bridge::asks::HOLD_MS`], counted from when it was first held. Kept in a file
//! so a gateway restart loses nothing and does not start the count again.

use crate::bridge::asks::AgentDelivery;

/// The file in the state directory.
pub const HELD_FILE: &str = "held-asks.json";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Held {
    pub id: u64,
    /// The machine it is for.
    pub machine: String,
    pub delivery: AgentDelivery,
    /// When it was first held or sent (ms).
    pub since: u64,
    /// The asking agent was told it is held (`ask_channel` returned `held`), so it is told when it is
    /// handed over or given up. A request sent while the machine was connected was reported delivered.
    #[serde(default)]
    pub told_held: bool,
    /// Given up at this time (ms) instead of after the hold time: a scheduled task's run waits only
    /// until its next run is due.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    /// Sent on the current link, followed by the Ping with this number. **Memory only**: after a
    /// restart, or on a new link, it is sent again.
    #[serde(skip)]
    pub sent: Option<u64>,
}

#[derive(Default, Debug)]
pub struct HeldBook {
    items: Vec<Held>,
    next_id: u64,
    next_ping: u64,
}

impl HeldBook {
    pub fn load(dir: &crate::state_dir::StateDir) -> Self {
        let items: Vec<Held> = serde_json::from_value(dir.read_json_or(HELD_FILE, serde_json::json!([]))).unwrap_or_default();
        let next_id = items.iter().map(|h| h.id).max().map_or(0, |m| m + 1);
        Self { items, next_id, next_ping: 1 }
    }

    pub fn save(&self, dir: &crate::state_dir::StateDir) {
        let value = serde_json::to_value(&self.items).unwrap_or_else(|_| serde_json::json!([]));
        if let Err(e) = dir.write_json_atomic(HELD_FILE, &value) {
            super::rlog("error", &format!("could not write {HELD_FILE}: {e}"));
        }
    }

    /// Keep a request for `machine`. Returns its id.
    pub fn hold(&mut self, machine: &str, delivery: AgentDelivery, now: u64, told_held: bool) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(Held { id, machine: machine.to_string(), delivery, since: now, told_held, until: None, sent: None });
        id
    }

    /// A Ping number for the request `id`, now written to its machine's link.
    pub fn sent(&mut self, id: u64) -> u64 {
        let n = self.next_ping;
        self.next_ping += 1;
        if let Some(h) = self.items.iter_mut().find(|h| h.id == id) {
            h.sent = Some(n);
        }
        n
    }

    /// `machine` answered the Ping `n`: everything sent to it before that Ping has been read.
    pub fn ponged(&mut self, machine: &str, n: u64) -> Vec<Held> {
        let (read, kept): (Vec<Held>, Vec<Held>) = std::mem::take(&mut self.items)
            .into_iter()
            .partition(|h| h.machine == machine && h.sent.is_some_and(|s| s <= n));
        self.items = kept;
        read
    }

    /// A new link to `machine`: what was held for it, and what it was sent before and did not confirm,
    /// goes (again), oldest first.
    pub fn to_send(&mut self, machine: &str) -> Vec<Held> {
        let mut out = Vec::new();
        for h in self.items.iter_mut().filter(|h| h.machine == machine) {
            h.sent = None;
            out.push(h.clone());
        }
        out.sort_by_key(|h| h.id);
        out
    }

    /// These were handed over and their agents told so: handing them over again (an unconfirmed one
    /// on the next link) is quiet.
    pub fn handed(&mut self, ids: &[u64]) {
        for h in self.items.iter_mut().filter(|h| ids.contains(&h.id)) {
            h.told_held = false;
        }
    }

    /// A copy of the request `id`, to send it.
    pub fn to_send_one(&self, id: u64) -> Option<Held> {
        self.items.iter().find(|h| h.id == id).cloned()
    }

    /// The asking agent was told the request `id` is held.
    pub fn told(&mut self, id: u64) {
        if let Some(h) = self.items.iter_mut().find(|h| h.id == id) {
            h.told_held = true;
        }
    }

    /// Drop the requests for the asked thread `channel`/`thread` (its exchange was closed).
    pub fn drop_thread(&mut self, channel: &str, thread: &str) -> Vec<Held> {
        let (gone, kept): (Vec<Held>, Vec<Held>) = std::mem::take(&mut self.items)
            .into_iter()
            .partition(|h| h.delivery.channel == channel && h.delivery.thread_ts == thread);
        self.items = kept;
        gone
    }

    /// How many requests are held for that thread, and since when (the oldest).
    pub fn of_thread(&self, channel: &str, thread: &str) -> Option<(usize, u64)> {
        let mine: Vec<&Held> = self
            .items
            .iter()
            .filter(|h| h.delivery.channel == channel && h.delivery.thread_ts == thread)
            .collect();
        let since = mine.iter().map(|h| h.since).min()?;
        Some((mine.len(), since))
    }

    /// Give up what was kept for `hold_ms` or longer.
    pub fn expire(&mut self, now: u64, hold_ms: u64) -> Vec<Held> {
        let (old, kept): (Vec<Held>, Vec<Held>) = std::mem::take(&mut self.items)
            .into_iter()
            .partition(|h| match h.until {
                Some(until) => now >= until,
                None => now.saturating_sub(h.since) >= hold_ms,
            });
        self.items = kept;
        old
    }

    /// Give the request `id` its own time to be given up at.
    pub fn set_until(&mut self, id: u64, until: u64) {
        if let Some(h) = self.items.iter_mut().find(|h| h.id == id) {
            h.until = Some(until);
        }
    }

    /// Drop the runs of the scheduled task `task` for thread `thread` still kept and not yet written to
    /// a link: a newer run stands for them. Returns what was dropped.
    pub fn drop_scheduled(&mut self, task: &str, thread: &str) -> Vec<Held> {
        let (gone, kept): (Vec<Held>, Vec<Held>) = std::mem::take(&mut self.items).into_iter().partition(|h| {
            h.sent.is_none() && h.delivery.thread_ts == thread && h.delivery.scheduled.as_ref().is_some_and(|m| m.task_id == task)
        });
        self.items = kept;
        gone
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Groups requests by the thread they were for, in order: (channel, thread, asking channel, asking
/// thread, how many).
pub fn by_thread(items: &[Held]) -> Vec<(String, String, String, String, usize)> {
    let mut out: Vec<(String, String, String, String, usize)> = Vec::new();
    for h in items {
        let d = &h.delivery;
        match out.iter_mut().find(|(c, t, ..)| *c == d.channel && *t == d.thread_ts) {
            Some(row) => row.4 += 1,
            None => out.push((
                d.channel.clone(),
                d.thread_ts.clone(),
                d.origin_channel.clone().unwrap_or_default(),
                d.origin_thread.clone().unwrap_or_default(),
                1,
            )),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::DeliveryKind;

    fn ask(thread: &str, ts: &str) -> AgentDelivery {
        AgentDelivery { scheduled: None,
            channel: "C2".into(),
            thread_ts: thread.into(),
            ts: ts.into(),
            text: format!("request {ts}"),
            origin_channel: Some("C1".into()),
            origin_thread: Some("1.1".into()),
            kind: DeliveryKind::Ask,
            needs_human: false,
            quotes: Default::default(),
            auto_title: None,
        }
    }

    #[test]
    fn a_pong_confirms_only_what_was_sent_before_its_ping() {
        let mut b = HeldBook::default();
        let a = b.hold("pve", ask("9.1", "9.1"), 0, false);
        let c = b.hold("pve", ask("9.1", "9.2"), 0, false);
        let pa = b.sent(a);
        let _pc = b.sent(c);
        let read = b.ponged("pve", pa);
        assert_eq!(read.iter().map(|h| h.id).collect::<Vec<_>>(), vec![a]);
        // Another machine's Pong confirms nothing here
        assert!(b.ponged("dock", 99).is_empty());
        assert_eq!(b.of_thread("C2", "9.1").map(|x| x.0), Some(1));
    }

    #[test]
    fn a_new_link_sends_again_what_was_not_confirmed_oldest_first() {
        let mut b = HeldBook::default();
        let first = b.hold("pve", ask("9.1", "9.1"), 0, true);
        let second = b.hold("pve", ask("9.1", "9.2"), 0, true);
        b.sent(first);
        let again = b.to_send("pve");
        assert_eq!(again.iter().map(|h| h.id).collect::<Vec<_>>(), vec![first, second]);
        assert!(again.iter().all(|h| h.told_held), "the copies say who was told it is held");
        b.handed(&[first, second]);
        assert!(b.to_send("pve").iter().all(|h| !h.told_held), "told once: handing over again is quiet");
    }

    #[test]
    fn expiry_counts_from_when_it_was_first_kept() {
        let mut b = HeldBook::default();
        b.hold("pve", ask("9.1", "9.1"), 1_000, true);
        b.hold("pve", ask("8.1", "8.1"), 5_000, true);
        assert!(b.expire(1_000 + 9_999, 10_000).is_empty());
        let gone = b.expire(1_000 + 10_000, 10_000);
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].delivery.thread_ts, "9.1");
    }

    #[test]
    fn grouped_by_the_thread_they_were_for() {
        let mut b = HeldBook::default();
        b.hold("pve", ask("9.1", "9.1"), 0, true);
        b.hold("pve", ask("8.1", "8.1"), 0, true);
        b.hold("pve", ask("9.1", "9.2"), 0, true);
        let groups = by_thread(&b.to_send("pve"));
        assert_eq!(
            groups,
            vec![
                ("C2".into(), "9.1".into(), "C1".into(), "1.1".into(), 2),
                ("C2".into(), "8.1".into(), "C1".into(), "1.1".into(), 1),
            ]
        );
    }
}
