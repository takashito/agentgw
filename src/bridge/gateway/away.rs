//! Machines that stay away: the Owner is told once a machine that is normally on has been
//! disconnected for [`LONG_AWAY_MS`].
//!
//! The 🔴 line home gets when a link drops ([`super::Presence`]) is said once, says nothing about
//! how long, and reads the same for a laptop that went to sleep and for a desktop that hung: on
//! 2026-12-06 a machine that hung at 21:35 sat next to a laptop's line from the same second, and
//! went unnoticed for nearly five hours under the update posts that followed.
//!
//! So a machine that is **normally on** and has been away for [`LONG_AWAY_MS`] gets a line of its
//! own that **mentions the Owner**, once per outage; and a line when it is back. Machines that are
//! away as a matter of course (a Mac laptop, by default) get neither.
//!
//! **When it went away is read from the record** (`access.json`'s `lastSeen`, written when a link
//! comes up and when it drops), so a gateway restart neither forgets an outage nor starts one; and
//! **who was told is kept in a file** ([`AWAY_FILE`]), so a gateway restarted by every deploy does
//! not tell the same outage again.

use std::collections::HashMap;

/// How long a machine that is normally on may be away before the Owner is told.
pub const LONG_AWAY_MS: u64 = 15 * 60 * 1000;

/// A gateway that has just started gives the machines this long to dial back in before it reads
/// any of them as away: the gateway was the one away.
pub const STARTUP_GRACE_MS: u64 = 3 * 60 * 1000;

/// Machine → the `lastSeen` of the outage the Owner was told about.
pub const AWAY_FILE: &str = "away-told.json";

/// The machines that are away as a matter of course, by name, when the gateway's `.env` says so
/// (comma-separated). Unset: every Mac (a laptop that sleeps).
pub const MAY_SLEEP_ENV: &str = "AGENTGW_MAY_SLEEP";

/// Whether a machine is one that is away as a matter of course. `listed` is
/// [`MAY_SLEEP_ENV`]'s value when it is set.
pub fn may_sleep(id: &str, triple: &str, listed: Option<&str>) -> bool {
    match listed {
        Some(names) => names.split(',').map(str::trim).any(|n| n == id),
        None => triple.contains("apple-darwin"),
    }
}

/// The outages already told, kept across restarts.
#[derive(Default, Debug, PartialEq)]
pub struct AwayBook {
    pub told: HashMap<String, String>,
}

impl AwayBook {
    pub fn load(dir: &crate::state_dir::StateDir) -> Self {
        let told = serde_json::from_value(dir.read_json_or(AWAY_FILE, serde_json::json!({}))).unwrap_or_default();
        Self { told }
    }

    pub fn save(&self, dir: &crate::state_dir::StateDir) {
        let value = serde_json::to_value(&self.told).unwrap_or_else(|_| serde_json::json!({}));
        if let Err(e) = dir.write_json_atomic(AWAY_FILE, &value) {
            super::rlog("error", &format!("could not write {AWAY_FILE}: {e}"));
        }
    }
}

/// One machine as the check sees it.
pub struct Seen<'a> {
    pub id: &'a str,
    pub triple: &'a str,
    /// `lastSeen` from the record (empty when there is none).
    pub last_seen: &'a str,
    pub connected: bool,
}

/// The machines to tell the Owner about now, with when they went away (ms): normally on, away for
/// [`LONG_AWAY_MS`], not told about this outage yet. Marks them told in `book`.
pub fn due(machines: &[Seen], book: &mut AwayBook, listed: Option<&str>, now: u64) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    for m in machines {
        if m.connected || may_sleep(m.id, m.triple, listed) {
            continue;
        }
        let Some(since) = crate::clock::WallClock::parse_iso8601_ms(m.last_seen) else { continue };
        if now.saturating_sub(since) < LONG_AWAY_MS || book.told.get(m.id).map(String::as_str) == Some(m.last_seen) {
            continue;
        }
        book.told.insert(m.id.to_string(), m.last_seen.to_string());
        out.push((m.id.to_string(), since));
    }
    out.sort();
    out
}

/// `21:35 JST` — a time as the Owner reads it.
fn clock_time(ms: u64) -> String {
    let offset = crate::clock::shown_offset_ms(ms);
    let t = chrono::DateTime::from_timestamp_millis(ms as i64 + offset).unwrap_or_default();
    format!("{} {}", t.format("%H:%M"), crate::clock::zone_abbrev_at(ms))
}

/// `4 h 55 min` / `17 min`.
fn span(ms: u64) -> String {
    let min = ms / 60_000;
    match (min / 60, min % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// The line home gets, mentioning the Owner, when a machine has been away for long.
pub fn away_text(id: &str, owner: Option<&str>, since: u64, now: u64, channels: &[String]) -> String {
    let who = owner.map(|o| format!("<@{o}> ")).unwrap_or_default();
    let place = match channels.is_empty() {
        true => "Posts for it".to_string(),
        false => format!("Posts in {}", channels.iter().map(|c| format!("<#{c}>")).collect::<Vec<_>>().join(" ")),
    };
    format!(
        ":rotating_light: {who}*{id}* has been offline for {} (since {}). {place} get no answer until it is back.",
        span(now.saturating_sub(since)),
        clock_time(since),
    )
}

/// The line home gets when a machine the Owner was told about is back.
pub fn back_text(id: &str, since: u64, now: u64) -> String {
    format!(":large_green_circle: *{id}* is connected again after {} offline.", span(now.saturating_sub(since)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_796_560_505_000; // 2026-12-06T12:35:05Z

    fn at(ms: u64) -> String {
        crate::clock::iso8601(ms)
    }

    #[test]
    fn a_mac_may_sleep_unless_a_list_says_otherwise() {
        assert!(may_sleep("mbp", "aarch64-apple-darwin", None));
        assert!(!may_sleep("nuc", "x86_64-pc-windows-gnullvm", None));
        assert!(!may_sleep("mbp", "aarch64-apple-darwin", Some("lap, other")));
        assert!(may_sleep("lap", "x86_64-unknown-linux-musl", Some("lap, other")));
    }

    /// Told once per outage, only for a machine normally on, only after the wait; a new outage is told again.
    #[test]
    fn a_long_outage_of_a_machine_normally_on_is_told_once() {
        let (nuc, mbp) = (at(T0), at(T0));
        fn m<'a>(id: &'a str, triple: &'a str, seen: &'a str, connected: bool) -> Seen<'a> {
            Seen { id, triple, last_seen: seen, connected }
        }
        let win = "x86_64-pc-windows-gnullvm";
        let mut book = AwayBook::default();
        fn all<'a>(n: &'a str, b: &'a str) -> Vec<Seen<'a>> {
            let win = "x86_64-pc-windows-gnullvm";
            vec![m("mbp", "aarch64-apple-darwin", b, false), m("nuc", win, n, false), m("pve", "x86_64-unknown-linux-musl", "", true)]
        }
        assert!(due(&all(&nuc, &mbp), &mut book, None, T0 + LONG_AWAY_MS - 1).is_empty(), "not yet");
        assert_eq!(due(&all(&nuc, &mbp), &mut book, None, T0 + LONG_AWAY_MS), vec![("nuc".to_string(), T0)]);
        assert!(due(&all(&nuc, &mbp), &mut book, None, T0 + 4 * LONG_AWAY_MS).is_empty(), "told already");
        // Back, and away again later: a new outage
        let again = at(T0 + 5 * LONG_AWAY_MS);
        assert_eq!(due(&all(&again, &mbp), &mut book, None, T0 + 6 * LONG_AWAY_MS), vec![("nuc".to_string(), T0 + 5 * LONG_AWAY_MS)]);
        // Connected: nothing, whatever the record says
        assert!(due(&[m("nuc", win, &at(T0), true)], &mut AwayBook::default(), None, T0 + 9 * LONG_AWAY_MS).is_empty());
    }

    #[test]
    fn the_lines() {
        let _g = crate::clock::OWNER_ZONE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::clock::set_owner_zone("Asia/Tokyo");
        let text = away_text("nucbox", Some("U_OWNER"), T0, T0 + 15 * 60_000, &["C1".into()]);
        assert_eq!(
            text,
            ":rotating_light: <@U_OWNER> *nucbox* has been offline for 15 min (since 21:35 JST). Posts in <#C1> get no answer until it is back."
        );
        assert_eq!(back_text("nucbox", T0, T0 + (4 * 60 + 55) * 60_000), ":large_green_circle: *nucbox* is connected again after 4 h 55 min offline.");
        assert_eq!(span(2 * 3_600_000), "2 h");
    }
}
