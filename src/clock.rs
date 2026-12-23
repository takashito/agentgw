//! Time: epoch milliseconds, the wall clock `/usage` prints, and the injectable [`Clock`].

use chrono::{DateTime, Datelike, Local, Month, NaiveDate, NaiveDateTime, TimeDelta, Timelike};
use std::time::{SystemTime, UNIX_EPOCH};

/// The current epoch in milliseconds.
///
/// Times are **passed around as plain `u64`** — a newtype would protect nothing, since every time in
/// this repo (`deadline_ms` / `spawned_at_ms` / `until_ms` …) is epoch ms.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// `2026-07-27T12:00:00.000Z`
pub fn iso8601(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// `2026-07-27T21:00:00.000+09:00` — [`iso8601`] in the zone times are shown in (the Owner's — see
/// below), with its offset, so an agent can quote it to people without converting from UTC.
pub fn iso8601_shown(ms: u64) -> String {
    iso8601_at_offset(ms, shown_offset_ms(ms))
}

/// `ms` at a fixed offset (ms east of UTC), as RFC 3339 with milliseconds.
pub(crate) fn iso8601_at_offset(ms: u64, offset_ms: i64) -> String {
    let offset = chrono::FixedOffset::east_opt((offset_ms / 1000) as i32)
        .unwrap_or_else(|| chrono::FixedOffset::east_opt(0).expect("zero offset"));
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .unwrap_or_default()
        .with_timezone(&offset)
        .format("%Y-%m-%dT%H:%M:%S%.3f%:z")
        .to_string()
}

// ── the zone times are shown in ─────────────────────────────────────────────────
// Times shown to people are in **the Owner's zone**, wherever the machine is. In order:
// 1. `TZ` in `.env` (or the service's environment) — set by hand, it always wins
// 2. the Owner's zone in Slack (`users.info` → `tz`), asked by each Bridge at start-up and every hour
//    ([`set_owner_zone`]), and kept in `<state>/owner-tz` for a start-up when Slack does not answer
// 3. the system's zone
// The zone is handed to the Claude Code that agentgw starts (its `TZ`), so `/usage` names the same one.
// Offsets come from jiff's zone database: the system's on Linux and macOS, one built in on Windows,
// which has none — so any zone works on every machine.

/// The Owner's zone from Slack (step 2 above). `None` = not known yet.
static OWNER_ZONE: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// Take the Owner's zone from Slack. Returns whether it changed. A name the zone database does not
/// know is not taken (it could not be shown).
pub fn set_owner_zone(name: &str) -> bool {
    let name = name.trim();
    if jiff::tz::TimeZone::get(name).is_err() {
        return false;
    }
    let mut z = OWNER_ZONE.write().unwrap_or_else(|e| e.into_inner());
    if z.as_deref() == Some(name) {
        return false;
    }
    *z = Some(name.to_string());
    true
}

/// Tests that change the Owner's zone take this, so they do not see each other's.
#[cfg(test)]
pub(crate) static OWNER_ZONE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn owner_zone() -> Option<String> {
    OWNER_ZONE.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The name of the zone times are shown in, the way Claude Code names it (`Asia/Tokyo`, `UTC`).
pub fn zone_label() -> String {
    shown_zone().0
}

/// The shown zone's short name at `ms` (`JST`), for times written in Japanese. Where the zone
/// database has no short name it gives the offset (`+09`).
pub fn zone_abbrev_at(ms: u64) -> String {
    let tz = shown_zone().1;
    jiff::Timestamp::from_millisecond(ms as i64)
        .map(|t| t.to_zoned(tz).strftime("%Z").to_string())
        .unwrap_or_else(|_| zone_label())
}

/// The zone to hand to the Claude Code agentgw starts, as its `TZ`. `None` = leave its own.
pub fn tz_env() -> Option<String> {
    if cfg!(test) {
        return None; // tests never depend on the shell they run in
    }
    let (name, _) = shown_zone();
    jiff::tz::TimeZone::get(&name).is_ok().then_some(name)
}

/// The shown zone: its name and the zone itself.
fn shown_zone() -> (String, jiff::tz::TimeZone) {
    let system = jiff::tz::TimeZone::try_system().ok();
    let system_name = system.as_ref().and_then(|z| z.iana_name().map(str::to_string));
    let name = pick_zone(
        std::env::var("TZ").ok().as_deref(),
        owner_zone().as_deref(),
        system_name.as_deref(),
    );
    match name.as_deref().map(jiff::tz::TimeZone::get) {
        Some(Ok(tz)) => (label_of(name.as_deref().unwrap_or_default()), tz),
        _ => {
            let tz = system.unwrap_or(jiff::tz::TimeZone::UTC);
            (offset_label(offset_ms_in(&tz, now_ms())), tz)
        }
    }
}

/// Which zone name wins: `TZ`, then the Owner's, then the system's. A name the database does not
/// know is passed over.
fn pick_zone(tz: Option<&str>, owner: Option<&str>, system: Option<&str>) -> Option<String> {
    // A leading `:` is POSIX for "a file name" (`:Asia/Tokyo`)
    let named = |z: Option<&str>| {
        z.map(|t| t.trim().trim_start_matches(':').to_string())
            .filter(|t| !t.is_empty() && jiff::tz::TimeZone::get(t).is_ok())
    };
    named(tz).or_else(|| named(owner)).or_else(|| named(system))
}

/// Claude Code writes the zone of UTC as `UTC`.
fn label_of(name: &str) -> String {
    match name {
        "Etc/UTC" | "UTC" | "Etc/Universal" | "Universal" | "Zulu" | "Etc/Zulu" => "UTC".to_string(),
        n => n.to_string(),
    }
}

/// `UTC`, `UTC+9`, `UTC+5:30` — for a zone without a name.
fn offset_label(offset_ms: i64) -> String {
    let minutes = offset_ms / 60_000;
    let (sign, m) = if minutes < 0 { ('-', -minutes) } else { ('+', minutes) };
    match (m / 60, m % 60) {
        (0, 0) => "UTC".to_string(),
        (h, 0) => format!("UTC{sign}{h}"),
        (h, mm) => format!("UTC{sign}{h}:{mm:02}"),
    }
}

/// The offset of `tz` at epoch ms `at`, in ms east of UTC.
fn offset_ms_in(tz: &jiff::tz::TimeZone, at: u64) -> i64 {
    let ts = jiff::Timestamp::from_millisecond(at as i64).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    i64::from(tz.to_offset(ts).seconds()) * 1000
}

/// The shown zone's offset at epoch ms `at`.
pub(crate) fn shown_offset_ms(at: u64) -> i64 {
    offset_ms_in(&shown_zone().1, at)
}

/// `21:35 JST` — a time of day in the shown zone, as the Owner reads it.
pub fn clock_time(ms: u64) -> String {
    let t = chrono::DateTime::from_timestamp_millis(ms as i64 + shown_offset_ms(ms)).unwrap_or_default();
    format!("{} {}", t.format("%H:%M"), zone_abbrev_at(ms))
}

/// A reset clause as Claude Code wrote it (`Nov 29, 9:40am (UTC)`), in the shown zone
/// (`Nov 29, 6:40pm (Asia/Tokyo)`). Claude Code writes the zone of the machine it runs on: on Windows
/// it does not follow `TZ`, and an agent started before the zone changed keeps the old one. Left as
/// is when it already names the shown zone, names none, or cannot be read.
pub fn reset_text_here(text: &str) -> String {
    reset_text_in(text, now_ms(), &zone_label(), shown_offset_ms)
}

fn reset_text_in(text: &str, now: u64, label: &str, offset_at: impl Fn(u64) -> i64) -> String {
    let Some(note) = WallClock::zone_note(text) else {
        return text.to_string();
    };
    if label_of(&note) == label {
        return text.to_string();
    }
    let Some(ms) = WallClock::parse_reset_epoch(text, now) else {
        return text.to_string();
    };
    format!("{} ({label})", WallClock::at_offset(ms, offset_at(ms)).claude_like())
}

/// This host's own offset now (its `TZ`, else its system zone) — the zone Claude Code writes in when
/// its text names none.
fn host_offset_ms() -> i64 {
    i64::from(Local::now().offset().local_minus_utc()) * 1000
}

// ── wall clock ─────────────────────────────────────────────────────────────
// The Bridge and the TUI run on the same host in the same zone, so no zone conversion is needed:
// "subtracting wall clock from wall clock" is enough. The calendar itself is left to `chrono`; all
// that lives here is "how to read what `/usage` writes".

/// A wall clock without a time zone (to the minute — no seconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WallClock(NaiveDateTime);

impl WallClock {
    /// Tokyo's offset. The display side ([`limited_notice`](crate::bridge::turn::limited_notice)) shows
    /// times in Tokyo time. **Reading** a reset time does not assume it — hosts are not all on Tokyo
    /// time (see [`Self::parse_reset_epoch`]).
    const TOKYO_OFFSET_MS: i64 = 9 * 3_600_000;

    /// One wall-clock time to the minute. Nonexistent dates (Feb 30 etc.) are None.
    pub fn new(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> Option<Self> {
        NaiveDate::from_ymd_opt(year, month, day)?
            .and_hms_opt(hour, minute, 0)
            .map(Self)
    }

    /// Epoch ms → Tokyo wall clock. Shift, then read as a plain wall clock (= local time at +9:00).
    /// Unrepresentable values fall back to the epoch, which never happens with real epoch ms.
    pub fn tokyo(ms: u64) -> Self {
        Self::at_offset(ms, Self::TOKYO_OFFSET_MS)
    }

    /// Wraps it, dropping anything below a second.
    fn of(t: NaiveDateTime) -> Self {
        Self(
            t.with_second(0)
                .and_then(|t| t.with_nanosecond(0))
                .unwrap_or(t),
        )
    }

    /// N minutes later.
    pub(super) fn plus_minutes(&self, minutes: i64) -> Self {
        Self(
            self.0
                .checked_add_signed(TimeDelta::minutes(minutes))
                .unwrap_or(self.0),
        )
    }

    /// Minutes elapsed if `to` is at or after `from`, None if `to` is earlier.
    pub fn minutes_to(from: &WallClock, to: &WallClock) -> Option<i64> {
        let diff = (to.0 - from.0).num_minutes();
        (diff >= 0).then_some(diff)
    }

    /// Turns `/usage`'s `resets …` clause into "the next time that wall clock comes around". Handles the two
    /// forms the TUI prints (`Jun 28 at 5:30pm (Asia/Tokyo)` and a bare `5pm` / `3:59am`); None if unreadable
    /// (the caller treats None as "not enough data" and errs on the safe side).
    pub fn parse_reset(reset: &str, now: &WallClock) -> Option<WallClock> {
        let (hour, minute) = Self::clock_time(reset)?;
        if let Some((month, day)) = Self::month_day(reset) {
            // With month and day: put it in this year. Only a date far behind (half a year) means next
            // year — the Dec→Jan window seen from the old year. A date a little behind is a window that
            // already closed; rolling it a year ahead blocked requests for a year (seen 2026-11-28)
            let cand = Self::new(now.year(), month, day, hour, minute)?;
            let far_behind = WallClock::minutes_to(&cand, now).is_some_and(|m| m > 183 * 24 * 60);
            return Some(if far_behind {
                Self::new(now.year() + 1, month, day, hour, minute)?
            } else {
                cand
            });
        }
        // Time only: that time today, or tomorrow if it has passed (including exactly now)
        let cand = Self::new(now.year(), now.month(), now.day(), hour, minute)?;
        Some(
            if WallClock::minutes_to(now, &cand).is_some_and(|m| m > 0) {
                cand
            } else {
                cand.plus_minutes(24 * 60)
            },
        )
    }

    /// Turns the reset time Claude Code announced into epoch ms. The parsing itself is left to the same
    /// [`Self::parse_reset`] as `/usage` — it is the same format from the same TUI, so with two copies
    /// one always gets fixed alone and they drift apart.
    ///
    /// The wall clock is read in the zone the text names (`(UTC)`, `(Asia/Tokyo)`) — Claude Code prints
    /// the host's zone, and a host on UTC is not on Tokyo time. Without a note, the host's own zone.
    pub fn parse_reset_epoch(text: &str, now_ms: u64) -> Option<u64> {
        Self::parse_reset_epoch_in(text, now_ms, host_offset_ms())
    }

    /// [`Self::parse_reset_epoch`] with the zone to use when the text names none (ms east of UTC).
    pub(crate) fn parse_reset_epoch_in(text: &str, now_ms: u64, default_offset_ms: i64) -> Option<u64> {
        let offset = Self::zone_note_offset_ms(text).unwrap_or(default_offset_ms);
        let now = Self::at_offset(now_ms, offset);
        let wall = Self::parse_reset(text, &now)?;
        u64::try_from(wall.0.and_utc().timestamp_millis() - offset).ok()
    }

    /// The offset of the zone named in the text (`(UTC)`, `(Asia/Tokyo)`, any name in the zone
    /// database), now. `None` = no (known) note.
    fn zone_note_offset_ms(text: &str) -> Option<i64> {
        let name = Self::zone_note(text)?;
        let tz = jiff::tz::TimeZone::get(&name).ok()?;
        Some(offset_ms_in(&tz, now_ms()))
    }

    /// The zone named in the text, as a zone database name. `None` = no (known) note.
    fn zone_note(text: &str) -> Option<String> {
        let mut rest = text;
        while let Some(open) = rest.find('(') {
            let after = &rest[open + 1..];
            let close = after.find(')')?;
            let name = after[..close].trim();
            let name = match name.to_ascii_lowercase().as_str() {
                "utc" | "gmt" => "UTC",
                "jst" => "Asia/Tokyo",
                _ => name,
            };
            if jiff::tz::TimeZone::get(name).is_ok() {
                return Some(name.to_string());
            }
            rest = &after[close + 1..];
        }
        None
    }

    /// The way Claude Code writes a reset: `Nov 29, 6:40pm`, `Dec 2, 5pm`.
    fn claude_like(&self) -> String {
        let fmt = if self.0.minute() == 0 { "%b %-d, %-I%P" } else { "%b %-d, %-I:%M%P" };
        self.format(fmt).to_string()
    }

    /// [`Self::claude_like`] with the shown zone, as a reset clause reads after
    /// [`reset_text_here`]: `Dec 7, 9pm (Asia/Tokyo)`. For a wall clock in the shown zone.
    pub fn claude_like_here(&self) -> String {
        format!("{} ({})", self.claude_like(), zone_label())
    }

    /// Epoch ms → the wall clock at `offset_ms` east of UTC.
    pub(crate) fn at_offset(ms: u64, offset_ms: i64) -> Self {
        Self::of(
            DateTime::from_timestamp_millis(ms as i64 + offset_ms)
                .unwrap_or_default()
                .naive_utc(),
        )
    }

    /// The RFC3339 Claude Code writes to history (`2026-07-30T14:00:00.000Z`) to epoch ms.
    pub(crate) fn parse_iso8601_ms(s: &str) -> Option<u64> {
        u64::try_from(DateTime::parse_from_rfc3339(s).ok()?.timestamp_millis()).ok()
    }

    /// Same style as `/usage`'s `resets …` (`Jul 1 at 5:00 pm`).
    pub(super) fn reset_like(&self) -> String {
        self.format("%b %-d at %-I:%M %P").to_string()
    }

    /// [`Self::reset_like`] with the zone it is in, as `/usage` writes it: `Jul 1 at 5:00 pm (Asia/Tokyo)`.
    /// For a wall clock in the shown zone (see [`zone_label`]).
    pub fn reset_like_here(&self) -> String {
        format!("{} ({})", self.reset_like(), zone_label())
    }

    pub fn date(&self) -> NaiveDate {
        self.0.date()
    }

    /// `09:05`.
    pub fn hhmm(&self) -> String {
        self.0.format("%H:%M").to_string()
    }

    /// Epoch ms → the wall clock in the shown zone.
    pub fn here(ms: u64) -> Self {
        Self::at_offset(ms, shown_offset_ms(ms))
    }

    /// Now in the shown zone, to the minute.
    pub fn now_here() -> Self {
        Self::here(now_ms())
    }

    /// [`Self::parse_reset`] for text that may name its zone, as a wall clock in the shown zone. `now`
    /// is in the shown zone. Claude Code writes the zone of the process that printed it, which is not
    /// always the shown one (an agent started before the zone changed), so a note is turned into it.
    pub fn parse_reset_here(reset: &str, now: &WallClock) -> Option<WallClock> {
        Self::parse_reset_at(reset, now, shown_offset_ms(now_ms()))
    }

    /// [`Self::parse_reset_here`] with this host's offset given (ms east of UTC).
    pub(crate) fn parse_reset_at(reset: &str, now: &WallClock, host_offset_ms: i64) -> Option<WallClock> {
        let Some(note) = Self::zone_note_offset_ms(reset) else {
            return Self::parse_reset(reset, now);
        };
        let shift = (note - host_offset_ms) / 60_000;
        let wall = Self::parse_reset(reset, &now.plus_minutes(shift))?;
        Some(wall.plus_minutes(-shift))
    }

    /// Hand-written `\b(\d{1,2})(?::(\d{2}))?\s*(am|pm)\b` → 24-hour `(hour, minute)`.
    fn clock_time(s: &str) -> Option<(u32, u32)> {
        let b = s.as_bytes();
        for i in 0..b.len() {
            // `\b` — if the character before the digit is a word character, we are mid-number (the regex wouldn't start here either)
            if !b[i].is_ascii_digit() || (i > 0 && Self::is_word(b[i - 1] as char)) {
                continue;
            }
            let digits = b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
            if digits > 2 {
                continue; // `\d{1,2}` can't be followed by another digit
            }
            let mut j = i + digits;
            let mut minute = 0;
            if b.get(j) == Some(&b':')
                && b[j + 1..]
                    .iter()
                    .take(2)
                    .filter(|c| c.is_ascii_digit())
                    .count()
                    == 2
            {
                minute = s[j + 1..j + 3].parse().unwrap_or(0);
                j += 3;
            }
            while b.get(j).is_some_and(u8::is_ascii_whitespace) {
                j += 1;
            }
            let Some(tag) = s.get(j..j + 2) else { continue };
            let pm = tag.eq_ignore_ascii_case("pm");
            if !pm && !tag.eq_ignore_ascii_case("am") {
                continue;
            }
            if b.get(j + 2).is_some_and(|c| Self::is_word(*c as char)) {
                continue; // the `am` in `spam` is not am
            }
            let hour12: u32 = s[i..i + digits].parse().unwrap_or(0);
            if !(1..=12).contains(&hour12) {
                return None; // a "broken time" is given up on (no search for the next candidate)
            }
            return Some((
                match (hour12, pm) {
                    (12, false) => 0,
                    (12, true) => 12,
                    (h, true) => h + 12,
                    (h, false) => h,
                },
                minute,
            ));
        }
        None
    }

    /// Reads the **first** match of `\b([A-Za-z]{3,})\s+(\d{1,2})\b` as a month name. If the first
    /// match isn't a month name (`tomorrow 8am`), give up there and fall back to "time only".
    fn month_day(s: &str) -> Option<(u32, u32)> {
        let b = s.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if !b[i].is_ascii_alphabetic() || (i > 0 && Self::is_word(b[i - 1] as char)) {
                i += 1;
                continue;
            }
            let word = b[i..]
                .iter()
                .take_while(|c| c.is_ascii_alphabetic())
                .count();
            let mut j = i + word;
            if word < 3 || !b.get(j).is_some_and(u8::is_ascii_whitespace) {
                i += word;
                continue;
            }
            while b.get(j).is_some_and(u8::is_ascii_whitespace) {
                j += 1;
            }
            let digits = b[j..].iter().take_while(|c| c.is_ascii_digit()).count();
            // `\d{1,2}\b` — no match with 3+ digits, or a word character right after the digits
            if digits == 0
                || digits > 2
                || b.get(j + digits).is_some_and(|c| Self::is_word(*c as char))
            {
                i = j;
                continue;
            }
            let month = s[i..i + 3].parse::<Month>().ok()?.number_from_month();
            return Some((month, s[j..j + digits].parse().ok()?));
        }
        None
    }

    /// The regex `\w` (word character). `\b` checks both sides with this.
    fn is_word(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '_'
    }
}

/// `year()` / `hour()` / `format()` — calendar reading and writing use `chrono`'s as is.
impl std::ops::Deref for WallClock {
    type Target = NaiveDateTime;
    fn deref(&self) -> &NaiveDateTime {
        &self.0
    }
}


// ── the clock ──

/// The time. Implemented by [`SystemClock`]; tests move a `fake::FakeClock` by hand.
pub trait Clock: Send + Sync + 'static {
    fn now_ms(&self) -> u64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        crate::clock::now_ms()
    }
}

pub type ClockRef = std::sync::Arc<dyn Clock>;

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    pub struct FakeClock(pub AtomicU64);

    impl FakeClock {
        pub fn at(ms: u64) -> Arc<FakeClock> {
            Arc::new(FakeClock(AtomicU64::new(ms)))
        }
        pub fn advance(&self, ms: u64) {
            self.0.fetch_add(ms, Ordering::SeqCst);
        }
    }

    impl Clock for FakeClock {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso8601_matches_known_instants() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00.000Z");
        // `date -u -j -f %Y-%m-%dT%H:%M:%S 2026-07-27T12:34:56 +%s` = 1785155696
        assert_eq!(iso8601(1_785_155_696_007), "2026-07-27T12:34:56.007Z");
        assert_eq!(iso8601(1_709_164_800_000), "2024-02-29T00:00:00.000Z"); // leap day
    }

    /// The same instants in a zone: the wall clock moves, the offset says by how much.
    #[test]
    fn iso8601_at_an_offset_names_the_offset() {
        assert_eq!(iso8601_at_offset(1_785_155_696_007, TOKYO), "2026-07-27T21:34:56.007+09:00");
        assert_eq!(iso8601_at_offset(1_709_164_800_000, 0), "2024-02-29T00:00:00.000+00:00");
        // west of UTC and a half-hour zone, across the date line
        assert_eq!(iso8601_at_offset(1_709_164_800_000, -5 * 3_600_000), "2024-02-28T19:00:00.000-05:00");
        assert_eq!(iso8601_at_offset(1_709_164_800_000, 19_800_000), "2024-02-29T05:30:00.000+05:30");
    }

    /// One wall-clock time. Tests aren't about the date, so make it writable on one line.
    fn wc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> WallClock {
        WallClock::new(year, month, day, hour, minute).expect("valid wall clock")
    }

    const TOKYO: i64 = WallClock::TOKYO_OFFSET_MS;

    /// Time only means "that time today, or tomorrow if past".
    /// With a month and day, that day. Text without a zone note is read in the given default zone.
    #[test]
    fn reset_time_is_read_in_tokyo_time() {
        let now = 1_785_387_600_000u64; // 2026-07-30T05:00:00Z = the 30th 14:00 JST
        let parse = |t| WallClock::parse_reset_epoch_in(t, now, TOKYO);
        // The 30th 23:00 JST = the 30th 14:00Z
        assert_eq!(parse("resets at 11pm"), Some(1_785_420_000_000));
        // A time already past rolls to the next day (13:00 JST < 14:00 JST)
        assert_eq!(parse("resets at 1pm"), Some(1_785_470_400_000));
        // With month and day: 2026-08-01 09:30 JST = 2026-08-01T00:30:00Z
        assert_eq!(parse("resets Aug 1 at 9:30am"), Some(1_785_544_200_000));
        // The 12-hour edge. 12am = 00:00 — today's midnight is past, so tomorrow's 00:00 JST
        assert_eq!(parse("resets at 12am"), Some(1_785_423_600_000));
        // `\b` — digits in the middle of a word are not a time
        assert_eq!(parse("at11pm"), None);
        assert_eq!(parse("resets soon"), None);
    }

    /// A host on UTC prints `(UTC)`. Reading that wall clock as Tokyo time put it 9 hours early =
    /// already past, which rolled it a whole year ahead and kept new requests blocked (seen 2026-11-28).
    #[test]
    fn reset_time_honours_the_zone_note() {
        let now = 1_795_881_900_000u64; // 2026-11-28T16:05:00Z
        let at_1809_utc = 1_795_889_340_000u64; // 2026-11-28T18:09:00Z
        // Whatever the default zone, the note wins
        for default in [0, TOKYO] {
            assert_eq!(
                WallClock::parse_reset_epoch_in("Nov 28, 6:09pm (UTC)", now, default),
                Some(at_1809_utc)
            );
            assert_eq!(
                WallClock::parse_reset_epoch_in("resets 6:09pm (UTC) · out of usage credits", now, default),
                Some(at_1809_utc)
            );
            // The same instant written in Tokyo time
            assert_eq!(
                WallClock::parse_reset_epoch_in("Nov 29, 3:09am (Asia/Tokyo)", now, default),
                Some(at_1809_utc)
            );
        }
        // No note: the default zone (the host's own, in production)
        assert_eq!(
            WallClock::parse_reset_epoch_in("Nov 28, 6:09pm", now, 0),
            Some(at_1809_utc)
        );
    }

    #[test]
    fn the_shown_zone_is_tz_then_the_owners_then_the_systems() {
        let pick = |tz, owner, system| pick_zone(tz, owner, system);
        // `TZ` (set by hand in `.env`) wins over the Owner's zone in Slack, which wins over the system's
        assert_eq!(pick(Some("Europe/Paris"), Some("Asia/Tokyo"), Some("Etc/UTC")).as_deref(), Some("Europe/Paris"));
        assert_eq!(pick(Some(":Europe/Paris"), None, None).as_deref(), Some("Europe/Paris"));
        assert_eq!(pick(None, Some("Asia/Tokyo"), Some("Etc/UTC")).as_deref(), Some("Asia/Tokyo"));
        assert_eq!(pick(Some(" "), Some("America/New_York"), Some("Etc/UTC")).as_deref(), Some("America/New_York"));
        assert_eq!(pick(None, None, Some("Asia/Tokyo")).as_deref(), Some("Asia/Tokyo"));
        // A name the zone database does not know is passed over
        assert_eq!(pick(Some("Mars/Olympus"), Some("Asia/Tokyo"), None).as_deref(), Some("Asia/Tokyo"));
        assert_eq!(pick(None, None, None), None);
    }

    #[test]
    fn zone_labels_read_like_claude_codes() {
        assert_eq!(label_of("Asia/Tokyo"), "Asia/Tokyo");
        assert_eq!(label_of("Etc/UTC"), "UTC");
        assert_eq!(offset_label(TOKYO), "UTC+9");
        assert_eq!(offset_label(0), "UTC");
        assert_eq!(offset_label(19_800_000), "UTC+5:30");
        assert_eq!(offset_label(-18_000_000), "UTC-5");
    }

    /// The offsets come from the zone database on every machine, summer time included.
    #[test]
    fn offsets_come_from_the_zone_database() {
        let at = |name: &str, ms: u64| offset_ms_in(&jiff::tz::TimeZone::get(name).unwrap(), ms);
        let nov = 1_795_881_900_000u64; // 2026-11-28T16:05:00Z
        let jul = 1_785_283_500_000u64; // 2026-07-29
        assert_eq!(at("Asia/Tokyo", nov), TOKYO);
        assert_eq!(at("America/New_York", nov), -5 * 3_600_000);
        assert_eq!(at("America/New_York", jul), -4 * 3_600_000);
        assert_eq!(at("Europe/London", jul), 3_600_000);
        // A note naming any zone is read
        assert_eq!(WallClock::zone_note_offset_ms("resets 5pm (Asia/Tokyo)"), Some(TOKYO));
        assert_eq!(WallClock::zone_note_offset_ms("resets 5pm (UTC)"), Some(0));
        assert!(WallClock::zone_note_offset_ms("resets 5pm (America/New_York)").is_some());
        assert_eq!(WallClock::zone_note_offset_ms("5-hour limit (resets 5pm)"), None);
    }

    /// Claude Code on a machine in another zone (or on Windows, which ignores `TZ`) wrote the reset in
    /// its own zone; it is shown in the Owner's, the way Claude Code writes it.
    #[test]
    fn a_reset_in_another_zone_is_shown_in_ours() {
        let now = 1_795_939_000_000u64; // 2026-11-29T07:56:40Z
        let tokyo = |_: u64| TOKYO;
        assert_eq!(reset_text_in("Nov 29, 9:40am (UTC)", now, "Asia/Tokyo", tokyo), "Nov 29, 6:40pm (Asia/Tokyo)");
        assert_eq!(reset_text_in("Dec 2, 8am (UTC)", now, "Asia/Tokyo", tokyo), "Dec 2, 5pm (Asia/Tokyo)");
        // From Tokyo to an Owner in New York (summer time is read from the database)
        let ny = |ms: u64| offset_ms_in(&jiff::tz::TimeZone::get("America/New_York").unwrap(), ms);
        assert_eq!(
            reset_text_in("Nov 29, 6:40pm (Asia/Tokyo)", now, "America/New_York", ny),
            "Nov 29, 4:40am (America/New_York)"
        );
        // Already in the shown zone, no zone, or unreadable: as is
        assert_eq!(reset_text_in("Nov 29, 6:40pm (Asia/Tokyo)", now, "Asia/Tokyo", tokyo), "Nov 29, 6:40pm (Asia/Tokyo)");
        assert_eq!(reset_text_in("Nov 29, 9:40am (Etc/UTC)", now, "UTC", |_| 0), "Nov 29, 9:40am (Etc/UTC)");
        assert_eq!(reset_text_in("5:30pm", now, "Asia/Tokyo", tokyo), "5:30pm");
        assert_eq!(reset_text_in("soon (UTC)", now, "Asia/Tokyo", tokyo), "soon (UTC)");
    }

    #[test]
    fn the_owners_zone_is_taken_only_when_known() {
        let _one = OWNER_ZONE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!set_owner_zone("Mars/Olympus"));
        assert!(set_owner_zone("Asia/Tokyo") || owner_zone().as_deref() == Some("Asia/Tokyo"));
        assert!(!set_owner_zone("Asia/Tokyo"), "the same zone again is no change");
    }

    /// `/usage` text that names another zone is turned into this host's wall clock.
    #[test]
    fn parse_reset_at_turns_a_noted_zone_into_ours() {
        // This host on Tokyo time, 2026-11-29 01:05 JST; the text written on a host on UTC
        let now = WallClock::new(2026, 11, 29, 1, 5).unwrap();
        assert_eq!(
            WallClock::parse_reset_at("Nov 28, 6:09pm (UTC)", &now, TOKYO),
            WallClock::new(2026, 11, 29, 3, 9)
        );
        assert_eq!(
            WallClock::parse_reset_at("6:09pm (UTC)", &now, TOKYO),
            WallClock::new(2026, 11, 29, 3, 9)
        );
        // Our own zone, or no note: read as is
        assert_eq!(
            WallClock::parse_reset_at("Nov 29, 3:09am (Asia/Tokyo)", &now, TOKYO),
            WallClock::new(2026, 11, 29, 3, 9)
        );
        assert_eq!(WallClock::parse_reset_at("3:09am", &now, TOKYO), WallClock::new(2026, 11, 29, 3, 9));
    }

    /// A dated reset a few hours in the past is the window that just closed, not next year's.
    #[test]
    fn a_dated_reset_just_past_is_not_next_year() {
        let now = 1_795_881_900_000u64; // 2026-11-28T16:05:00Z
        let got = WallClock::parse_reset_epoch_in("Nov 28, 9:09am (UTC)", now, 0).unwrap();
        assert_eq!(got, 1_795_856_940_000); // 2026-11-28T09:09:00Z, not 2027
    }

    #[test]
    fn minutes_between_same_day() {
        let from = wc(2026, 7, 29, 10, 0);
        let to = wc(2026, 7, 29, 12, 30);
        assert_eq!(WallClock::minutes_to(&from, &to), Some(150));
        assert_eq!(WallClock::minutes_to(&to, &from), None); // the past is None
    }

    #[test]
    fn minutes_between_crosses_month_and_year() {
        let from = wc(2026, 12, 31, 23, 0);
        let to = wc(2027, 1, 1, 1, 0);
        assert_eq!(WallClock::minutes_to(&from, &to), Some(120));
    }

    #[test]
    fn minutes_between_counts_the_leap_day() {
        // 2028 is a leap year — 2/28 → 3/1 is 2 days (1 day in 2027)
        let day = 24 * 60;
        let span = |year| WallClock::minutes_to(&wc(year, 2, 28, 0, 0), &wc(year, 3, 1, 0, 0));
        assert_eq!(span(2028), Some(2 * day));
        assert_eq!(span(2027), Some(day));
        // A year divisible by 100 but not 400 is not a leap year (2100/2 has 28 days)
        assert_eq!(span(2100), Some(day));
    }

    #[test]
    fn parse_reset_clock_bare_time_rolls_to_tomorrow_if_past() {
        let now = wc(2026, 7, 29, 18, 0);
        let future_today = WallClock::parse_reset("11:30pm", &now).unwrap();
        assert_eq!((future_today.day(), future_today.hour()), (29, 23));
        let past_today = WallClock::parse_reset("5:30pm", &now).unwrap(); // 17:30 is already past (now=18:00)
        assert_eq!(
            past_today.day(),
            30,
            "rolls to tomorrow when the bare time already passed"
        );
    }

    #[test]
    fn parse_reset_clock_bare_time_rolls_over_month_and_year_ends() {
        let eom = wc(2026, 6, 30, 18, 0);
        let next = WallClock::parse_reset("5pm", &eom).unwrap();
        assert_eq!(
            (next.year(), next.month(), next.day(), next.hour()),
            (2026, 7, 1, 17)
        );
        let eoy = wc(2026, 12, 31, 23, 30);
        let next = WallClock::parse_reset("11:00pm", &eoy).unwrap();
        assert_eq!((next.year(), next.month(), next.day()), (2027, 1, 1));
        // The day after 2/28 in a leap year is 2/29
        let leap = wc(2028, 2, 28, 23, 0);
        let next = WallClock::parse_reset("10pm", &leap).unwrap();
        assert_eq!((next.month(), next.day()), (2, 29));
    }

    #[test]
    fn parse_reset_clock_dated_rolls_to_next_year_only_across_new_year() {
        // Seen from late December, an early-January date is next year's
        let eoy = wc(2026, 12, 30, 12, 0);
        let jan = WallClock::parse_reset("Jan 2 at 5:30pm", &eoy).unwrap();
        assert_eq!(jan.year(), 2027);
        // A month back stays this year (a window that already closed — the caller drops it as past).
        // Resets are at most a week ahead, so "next year" is never meant here
        let now = wc(2026, 7, 29, 0, 0);
        let past = WallClock::parse_reset("Jun 28 at 5:30pm", &now).unwrap();
        assert_eq!(past.year(), 2026);
        let future = WallClock::parse_reset("Dec 1 at 5:30pm", &now).unwrap();
        assert_eq!(future.year(), 2026);
    }

    #[test]
    fn parse_reset_clock_shapes_and_junk() {
        let now = wc(2026, 7, 29, 9, 0);
        // The full real text (with the time zone note). Also the 12am/12pm wraparound
        let full = WallClock::parse_reset("Jul 1 at 5pm (Asia/Tokyo)", &now).unwrap();
        assert_eq!(
            (
                full.year(),
                full.month(),
                full.day(),
                full.hour(),
                full.minute()
            ),
            (2026, 7, 1, 17, 0)
        );
        assert_eq!(WallClock::parse_reset("12am", &now).unwrap().hour(), 0);
        assert_eq!(WallClock::parse_reset("12:15pm", &now).unwrap().hour(), 12);
        assert_eq!(WallClock::parse_reset("3:59AM", &now).unwrap().minute(), 59);
        // A word that isn't a month name falls back to "time only"
        let tomorrow = WallClock::parse_reset("tomorrow 8am", &now).unwrap();
        assert_eq!((tomorrow.month(), tomorrow.day()), (7, 30));
        assert_eq!(WallClock::parse_reset("", &now), None);
        assert_eq!(WallClock::parse_reset("in 5 hours", &now), None);
        assert_eq!(WallClock::parse_reset("13pm", &now), None); // outside 1–12
        assert_eq!(WallClock::parse_reset("5:30 spam", &now), None); // am/pm word boundary
    }

}
