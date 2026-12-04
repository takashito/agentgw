//! When a scheduled task runs: the times an agent gives (`schedule_add`'s `when`), read into a [`Timing`]
//! that answers "the next run after this moment" and "the runs missed between two moments".
//!
//! Every time is a wall clock in the task's time zone (an IANA name, `Asia/Tokyo` when left out): "daily
//! 09:00 in London" runs at London's 09:00 in winter and in summer. Moments are epoch milliseconds.
//! Daylight saving: a wall time the clocks skip runs once, shifted forward by the gap; a wall time the
//! clocks repeat runs once, the first time. Pure: no clock, no files, so the tests can walk any calendar.

use jiff::civil::{Date, DateTime, Time, Weekday};
use jiff::tz::TimeZone;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// The shortest interval accepted, in seconds (1 minute).
pub const MIN_INTERVAL_SECS: u32 = 60;
/// How far ahead a run is looked for: a rule that never matches within this ends the task.
const LOOK_AHEAD_DAYS: i64 = 400;
/// The zone a task without `time_zone` keeps.
pub const DEFAULT_ZONE: &str = "Asia/Tokyo";
const DAY_SECS: u32 = 86_400;

/// `when` as the agent writes it. Kept as given in schedules.json; [`When::timing`] checks it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct When {
    /// Runs at given times, `"2026-12-05 09:00"` (seconds optional), each once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub at: Vec<String>,
    /// Repeating runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub every: Vec<Every>,
    /// Days of the week a repeating run is skipped on (`"sat"`, `"sun"`, …).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub except_weekdays: Vec<String>,
    /// Dates a repeating run is skipped on, `"2026-12-31"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub except_dates: Vec<String>,
    /// Times of day a repeating run is skipped in, every day or on some days of the week.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub except_times: Vec<ExceptTime>,
    /// Given times, or spans between two given times, a repeating run is skipped in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub except_at: Vec<ExceptAt>,
    /// IANA zone the times are read in; `Asia/Tokyo` when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
}

/// A time-of-day span to skip, both ends included: `{"from": "12:00", "to": "13:00"}`. A `to` before
/// `from` runs on into the next day; `weekdays` are the days the span starts on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExceptTime {
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weekdays: Vec<String>,
}

/// One given time to skip (`"2026-12-24 18:00"`), or a span of them, both ends included.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExceptAt {
    One(String),
    Span { from: String, to: String },
}

/// One repeating rule: at `time` (every day, or on `weekdays`, or on `month_days`), or every `minutes`
/// / `seconds` between `from` and `to`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Every {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weekdays: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub month_days: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minutes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Rule {
    /// `time` is seconds into the day.
    At { time: u32, weekdays: Vec<Weekday>, month_days: Vec<u32> },
    Interval { secs: u32, from: u32, to: u32, weekdays: Vec<Weekday> },
}

/// A checked [`When`].
#[derive(Clone, Debug)]
pub struct Timing {
    zone_name: String,
    tz: TimeZone,
    /// The `at` times as wall clocks, and as moments.
    once: Vec<(DateTime, u64)>,
    rules: Vec<Rule>,
    except_weekdays: Vec<Weekday>,
    except_dates: Vec<Date>,
    except_times: Vec<TimeSpan>,
    /// Spans of wall clocks (a single time is a span from it to itself).
    except_at: Vec<(DateTime, DateTime)>,
}

/// A checked [`ExceptTime`]: seconds into the day.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TimeSpan {
    from: u32,
    to: u32,
    weekdays: Vec<Weekday>,
}

impl TimeSpan {
    /// Whether the wall time `t` on day `d` falls in this span (one starting on `d`, or the tail of
    /// one that started the day before).
    fn covers(&self, d: Date, t: u32) -> bool {
        let starts_on = |day: Date| self.weekdays.is_empty() || self.weekdays.contains(&day.weekday());
        if self.from <= self.to {
            return starts_on(d) && (self.from..=self.to).contains(&t);
        }
        (t >= self.from && starts_on(d)) || (t <= self.to && d.yesterday().is_ok_and(starts_on))
    }
}

fn parse_hms(s: &str) -> Option<u32> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if !(2..=3).contains(&parts.len()) || parts.iter().any(|p| p.len() != 2 || !p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let n: Vec<u32> = parts.iter().map(|p| p.parse().unwrap_or(99)).collect();
    let (h, m, sec) = (n[0], n[1], n.get(2).copied().unwrap_or(0));
    (h < 24 && m < 60 && sec < 60).then_some(h * 3600 + m * 60 + sec)
}

fn parse_time(s: &str) -> Result<u32, String> {
    parse_hms(s).ok_or_else(|| format!("`{s}` is not a time like 09:00 or 09:00:30"))
}

fn parse_date(s: &str) -> Result<Date, String> {
    let bad = || format!("`{s}` is not a date like 2026-12-31");
    let p: Vec<&str> = s.trim().split('-').collect();
    if p.len() != 3 || p[0].len() != 4 || p[1].len() != 2 || p[2].len() != 2 {
        return Err(bad());
    }
    let n: Vec<i16> = p.iter().map(|x| x.parse::<i16>()).collect::<Result<_, _>>().map_err(|_| bad())?;
    Date::new(n[0], n[1] as i8, n[2] as i8).map_err(|_| bad())
}

/// `"2026-12-24 18:00"` (seconds optional) as a wall clock.
fn parse_datetime(s: &str) -> Result<DateTime, String> {
    let bad = || format!("`{s}` is not a time like 2026-12-05 09:00 or 2026-12-05 09:00:30");
    let (d, t) = s.trim().split_once(' ').ok_or_else(bad)?;
    Ok(civil(parse_date(d).map_err(|_| bad())?, parse_hms(t).ok_or_else(bad)?))
}

fn civil(d: Date, secs: u32) -> DateTime {
    let t = Time::new((secs / 3600) as i8, (secs / 60 % 60) as i8, (secs % 60) as i8, 0).unwrap_or(Time::midnight());
    d.to_datetime(t)
}

fn secs_of(t: Time) -> u32 {
    t.hour() as u32 * 3600 + t.minute() as u32 * 60 + t.second() as u32
}

fn parse_weekday(s: &str) -> Result<Weekday, String> {
    let w = s.trim().to_lowercase();
    Ok(match w.as_str() {
        "mon" | "monday" | "月" => Weekday::Monday,
        "tue" | "tuesday" | "火" => Weekday::Tuesday,
        "wed" | "wednesday" | "水" => Weekday::Wednesday,
        "thu" | "thursday" | "木" => Weekday::Thursday,
        "fri" | "friday" | "金" => Weekday::Friday,
        "sat" | "saturday" | "土" => Weekday::Saturday,
        "sun" | "sunday" | "日" => Weekday::Sunday,
        _ => return Err(format!("`{s}` is not a day of the week (mon … sun)")),
    })
}

fn weekdays(list: &[String]) -> Result<Vec<Weekday>, String> {
    let mut out = Vec::new();
    for s in list {
        let w = parse_weekday(s)?;
        if !out.contains(&w) {
            out.push(w);
        }
    }
    out.sort_by_key(|w| w.to_monday_zero_offset());
    Ok(out)
}

/// A wall clock in `tz` → a moment. A skipped wall time moves forward by the gap; a repeated one takes
/// the first.
fn moment(tz: &TimeZone, dt: DateTime) -> Option<u64> {
    let ts = tz.to_ambiguous_timestamp(dt).compatible().ok()?;
    u64::try_from(ts.as_millisecond()).ok()
}

/// A moment → the wall clock in `tz`.
fn wall(tz: &TimeZone, ms: u64) -> DateTime {
    Timestamp::from_millisecond(ms as i64).unwrap_or(Timestamp::UNIX_EPOCH).to_zoned(tz.clone()).datetime()
}

impl When {
    /// Check it. The error says what is wrong, for the agent (English).
    pub fn timing(&self) -> Result<Timing, String> {
        if self.at.is_empty() && self.every.is_empty() {
            return Err("`when` needs `at` (given times) or `every` (repeating times)".into());
        }
        let zone_name = self.time_zone.clone().unwrap_or_else(|| DEFAULT_ZONE.into());
        let tz = TimeZone::get(zone_name.trim())
            .map_err(|_| format!("`{zone_name}` is not a time zone name like Asia/Tokyo or Europe/London"))?;
        let mut once = Vec::new();
        for s in &self.at {
            let dt = parse_datetime(s)?;
            let ms = moment(&tz, dt).ok_or_else(|| format!("`{s}` is not a time in {zone_name}"))?;
            once.push((dt, ms));
        }
        once.sort_by_key(|(_, ms)| *ms);
        once.dedup_by_key(|(_, ms)| *ms);
        let mut rules = Vec::new();
        for e in &self.every {
            let days = weekdays(&e.weekdays)?;
            if e.month_days.iter().any(|d| !(1..=31).contains(d)) {
                return Err("`month_days` are 1 … 31".into());
            }
            let interval = match (e.minutes, e.seconds) {
                (Some(_), Some(_)) => return Err("an `every` rule has `minutes` or `seconds`, not both".into()),
                (Some(m), None) => Some(m.saturating_mul(60)),
                (None, s) => s,
            };
            match (e.time.as_deref(), interval) {
                (Some(_), Some(_)) => return Err("an `every` rule has either `time` or an interval (`minutes` / `seconds`), not both".into()),
                (None, None) => return Err("an `every` rule needs `time` (\"09:00\") or `minutes` / `seconds`".into()),
                (Some(time), None) => {
                    if e.from.is_some() || e.to.is_some() {
                        return Err("`from` and `to` go with `minutes` / `seconds`".into());
                    }
                    if !days.is_empty() && !e.month_days.is_empty() {
                        return Err("an `every` rule has `weekdays` or `month_days`, not both".into());
                    }
                    let mut month_days = e.month_days.clone();
                    month_days.sort();
                    month_days.dedup();
                    rules.push(Rule::At { time: parse_time(time)?, weekdays: days, month_days });
                }
                (None, Some(secs)) => {
                    if !(MIN_INTERVAL_SECS..=DAY_SECS).contains(&secs) {
                        return Err("the interval is 1 minute (60 seconds) … 1 day".into());
                    }
                    if !e.month_days.is_empty() {
                        return Err("`month_days` goes with `time`".into());
                    }
                    let from = e.from.as_deref().map(parse_time).transpose()?.unwrap_or(0);
                    let to = e.to.as_deref().map(parse_time).transpose()?.unwrap_or(DAY_SECS - 1);
                    if to < from {
                        return Err("`to` is before `from`".into());
                    }
                    rules.push(Rule::Interval { secs, from, to, weekdays: days });
                }
            }
        }
        let except_weekdays = weekdays(&self.except_weekdays)?;
        let mut except_dates = self.except_dates.iter().map(|s| parse_date(s)).collect::<Result<Vec<_>, _>>()?;
        except_dates.sort();
        except_dates.dedup();
        if !rules.is_empty() && except_weekdays.len() == 7 {
            return Err("`except_weekdays` leaves no day for the repeating times".into());
        }
        let mut except_times = Vec::new();
        for e in &self.except_times {
            except_times.push(TimeSpan { from: parse_time(&e.from)?, to: parse_time(&e.to)?, weekdays: weekdays(&e.weekdays)? });
        }
        let mut except_at = Vec::new();
        for e in &self.except_at {
            let span = match e {
                ExceptAt::One(s) => {
                    let dt = parse_datetime(s)?;
                    (dt, dt)
                }
                ExceptAt::Span { from, to } => {
                    let (a, b) = (parse_datetime(from)?, parse_datetime(to)?);
                    if b < a {
                        return Err(format!("in `except_at`, `{to}` is before `{from}`"));
                    }
                    (a, b)
                }
            };
            except_at.push(span);
        }
        except_at.sort();
        Ok(Timing {
            zone_name: zone_name.trim().to_string(),
            tz,
            once,
            rules,
            except_weekdays,
            except_dates,
            except_times,
            except_at,
        })
    }
}

impl Timing {
    /// Japan time with no runs: the labels for a run whose task is gone or whose times no longer read.
    pub fn japan() -> Timing {
        Timing {
            zone_name: DEFAULT_ZONE.into(),
            tz: TimeZone::get(DEFAULT_ZONE).unwrap_or(TimeZone::fixed(jiff::tz::offset(9))),
            once: Vec::new(),
            rules: Vec::new(),
            except_weekdays: Vec::new(),
            except_dates: Vec::new(),
            except_times: Vec::new(),
            except_at: Vec::new(),
        }
    }

    pub fn is_jst(&self) -> bool {
        self.zone_name == DEFAULT_ZONE
    }

    fn day_excepted(&self, d: Date) -> bool {
        self.except_weekdays.contains(&d.weekday()) || self.except_dates.contains(&d)
    }

    /// Whether a repeating run due at wall time `t` on day `d` (as written, before any daylight-saving
    /// shift) is skipped by a time exception.
    fn time_excepted(&self, d: Date, t: u32) -> bool {
        let at = civil(d, t);
        self.except_times.iter().any(|s| s.covers(d, t)) || self.except_at.iter().any(|(a, b)| (*a..=*b).contains(&at))
    }

    /// The 1-based numbers of the repeating rules that never run within the look-ahead after `now`
    /// (the exceptions cover all their times).
    pub fn rules_never_running(&self, now: u64) -> Vec<usize> {
        (0..self.rules.len())
            .filter(|i| {
                let alone = Timing { once: Vec::new(), rules: vec![self.rules[*i].clone()], ..self.clone() };
                alone.next_repeat(now).is_none()
            })
            .map(|i| i + 1)
            .collect()
    }

    /// The repeating runs on local day `d`, as moments, in order.
    fn runs_on(&self, d: Date) -> Vec<u64> {
        if self.day_excepted(d) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for r in &self.rules {
            match r {
                Rule::At { time, weekdays, month_days } => {
                    let day_ok = (weekdays.is_empty() || weekdays.contains(&d.weekday()))
                        && (month_days.is_empty() || month_days.contains(&(d.day() as u32)));
                    if day_ok && !self.time_excepted(d, *time) {
                        out.extend(moment(&self.tz, civil(d, *time)));
                    }
                }
                Rule::Interval { secs, from, to, weekdays } => {
                    if !weekdays.is_empty() && !weekdays.contains(&d.weekday()) {
                        continue;
                    }
                    let mut t = *from;
                    while t <= *to {
                        if !self.time_excepted(d, t) {
                            out.extend(moment(&self.tz, civil(d, t)));
                        }
                        t += secs;
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The first repeating run strictly after `after`.
    fn next_repeat(&self, after: u64) -> Option<u64> {
        if self.rules.is_empty() {
            return None;
        }
        // Start a day early: a wall time shifted across midnight by a gap can land after `after`
        let mut d = wall(&self.tz, after).date().yesterday().ok()?;
        for _ in 0..=LOOK_AHEAD_DAYS + 1 {
            if let Some(t) = self.runs_on(d).into_iter().find(|t| *t > after) {
                return Some(t);
            }
            d = d.tomorrow().ok()?;
        }
        None
    }

    /// The first run strictly after `after` (epoch ms), or None when there is none left.
    pub fn next_after(&self, after: u64) -> Option<u64> {
        let once = self.once.iter().map(|(_, ms)| *ms).find(|t| *t > after);
        match (once, self.next_repeat(after)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// The runs due in `(after, upto]`: how many, and the latest of them. Counted a day at a time, so a
    /// 1-minute rule over a long stop (about 525,000 runs a year) is counted in full.
    pub fn due(&self, after: u64, upto: u64) -> Option<(usize, u64)> {
        let inside = |t: &u64| *t > after && *t <= upto;
        let mut runs: Vec<u64> = self.once.iter().map(|(_, ms)| *ms).filter(inside).collect();
        if !self.rules.is_empty() && upto > after {
            // A day early and late: a wall time shifted across midnight by a gap
            let (first, last) = (wall(&self.tz, after).date().yesterday().ok(), wall(&self.tz, upto).date().tomorrow().ok());
            if let (Some(mut d), Some(last)) = (first, last) {
                while d <= last {
                    runs.extend(self.runs_on(d).into_iter().filter(inside));
                    let Ok(next) = d.tomorrow() else { break };
                    d = next;
                }
            }
        }
        runs.sort();
        runs.dedup();
        runs.last().map(|t| (runs.len(), *t))
    }

    /// Every given time has passed and there are no repeating times.
    pub fn finished(&self, now: u64) -> bool {
        self.next_after(now).is_none()
    }

    /// The zone's name as the list and notices show it: "ロンドン時間" / "London time".
    pub fn zone_label(&self) -> String {
        zone_label(&self.zone_name)
    }

    /// A run's time with its date: "12月5日 09:00 JST", "12月5日 09:00 ロンドン時間(18:00 JST)".
    pub fn run_label(&self, ms: u64) -> String {
        let local = wall(&self.tz, ms);
        if self.is_jst() {
            return format!("{} {} JST", date_md(local.date()), hms(secs_of(local.time())));
        }
        let jst = jst_wall(ms);
        crate::t!(
            "{} {} {} ({} JST)",
            "{} {} {}({} JST)",
            date_md(local.date()),
            hms(secs_of(local.time())),
            self.zone_label(),
            hms(secs_of(jst.time()))
        )
    }

    /// A run's clock time alone: "09:00 JST", "09:00 ロンドン時間(18:00 JST)".
    pub fn time_label(&self, ms: u64) -> String {
        let local = wall(&self.tz, ms);
        if self.is_jst() {
            return format!("{} JST", hms(secs_of(local.time())));
        }
        crate::t!(
            "{} {} ({} JST)",
            "{} {}({} JST)",
            hms(secs_of(local.time())),
            self.zone_label(),
            hms(secs_of(jst_wall(ms).time()))
        )
    }

    /// When a late run started: "10:12 JST" / "10:12 ロンドン時間・19:12 JST".
    pub fn late_label(&self, ms: u64) -> String {
        let local = wall(&self.tz, ms);
        if self.is_jst() {
            return format!("{} JST", hms(secs_of(local.time())));
        }
        crate::t!("{} {}, {} JST", "{} {}・{} JST", hms(secs_of(local.time())), self.zone_label(), hms(secs_of(jst_wall(ms).time())))
    }

    fn zone_suffix(&self) -> String {
        if self.is_jst() {
            " JST".into()
        } else {
            format!(" {}", self.zone_label())
        }
    }

    /// A rule for the list, or (`short`) for an automatic name: the first month day only, no span
    /// or days for an interval, and no "JST".
    fn rule_text(&self, r: &Rule, short: bool) -> String {
        let z = if short && self.is_jst() { String::new() } else { self.zone_suffix() };
        match r {
            Rule::At { time, weekdays, .. } if is_workdays(weekdays) => {
                crate::t!("weekdays {}{}", "平日 {}{}", hms(*time), z)
            }
            Rule::At { time, weekdays, .. } if !weekdays.is_empty() => {
                crate::t!("every {} {}{}", "毎週 {} {}{}", day_list(weekdays), hms(*time), z)
            }
            Rule::At { time, month_days, .. } if !month_days.is_empty() => {
                let days = if short { &month_days[..1] } else { &month_days[..] };
                crate::t!("monthly on the {} at {}{}", "毎月 {} {}{}", month_day_list(days), hms(*time), z)
            }
            Rule::At { time, .. } => crate::t!("daily {}{}", "毎日 {}{}", hms(*time), z),
            Rule::Interval { secs, .. } if short => interval_text(*secs),
            Rule::Interval { secs, from, to, weekdays } => {
                let span = if *from == 0 && *to == DAY_SECS - 1 {
                    String::new()
                } else {
                    crate::t!(" ({}–{}{})", "({}〜{}{})", hms(*from), hms(*to), z)
                };
                let days = if weekdays.is_empty() {
                    String::new()
                } else if is_workdays(weekdays) {
                    crate::t!(" on weekdays", " 平日")
                } else {
                    crate::t!(" on {}", " {}", day_list(weekdays))
                };
                format!("{}{}{}", interval_text(*secs), days, span)
            }
        }
    }

    /// The short "when" an automatic name starts with: the first rule, or the first given time.
    pub fn short_when(&self, now: u64) -> String {
        if let Some(r) = self.rules.first() {
            return self.rule_text(r, true);
        }
        let first = self.once.iter().find(|(_, ms)| *ms > now).or(self.once.first());
        match first {
            Some((dt, _)) => {
                let z = if self.is_jst() { String::new() } else { format!(" {}", self.zone_label()) };
                format!("{} {}{}", date_md(dt.date()), hms(secs_of(dt.time())), z)
            }
            None => String::new(),
        }
    }

    /// The task's times for the list, in the current language: "毎日 09:00 JST(土日を除く)",
    /// "毎日 09:00 ロンドン時間(次は 18:00 JST)". `now` decides which given times are still to come.
    pub fn describe(&self, now: u64) -> String {
        let mut parts: Vec<String> = self.rules.iter().map(|r| self.rule_text(r, false)).collect();
        let mut s = parts.join(&crate::t!(", ", "、"));
        if !self.rules.is_empty() {
            let mut ex: Vec<String> = Vec::new();
            if !self.except_weekdays.is_empty() {
                ex.push(weekend_or_list(&self.except_weekdays));
            }
            ex.extend(self.except_dates.iter().map(|d| date_md(*d)));
            ex.extend(self.except_times.iter().map(span_text));
            ex.extend(self.except_at.iter().map(|(a, b)| at_span_text(*a, *b)));
            if !ex.is_empty() {
                let ex = ex.join(&crate::t!(", ", "・"));
                // One pair of brackets: "6時間ごと(08:00〜20:00 JST・土日を除く)"
                if let Some(open) = s.strip_suffix(')') {
                    s = format!("{open}{})", crate::t!(", except {}", "・{}を除く", ex));
                } else {
                    s += &crate::t!(" (except {})", "({}を除く)", ex);
                }
            }
        }
        parts.clear();
        let now_year = wall(&self.tz, now).date().year();
        let left: Vec<&(DateTime, u64)> = self.once.iter().filter(|(_, ms)| *ms > now).collect();
        if !left.is_empty() {
            let label = |dt: &DateTime| {
                let d = if dt.date().year() == now_year { date_md(dt.date()) } else { date_ymd(dt.date()) };
                format!("{} {}", d, hms(secs_of(dt.time())))
            };
            let z = self.zone_suffix();
            let once = if left.len() <= 3 {
                format!("{}{}", left.iter().map(|(dt, _)| label(dt)).collect::<Vec<_>>().join(&crate::t!(", ", "・")), z)
            } else {
                crate::t!(
                    "{}{} and {} more (last {}{})",
                    "{}{} ほか{}回(最後は {}{})",
                    label(&left[0].0),
                    z,
                    left.len() - 1,
                    label(&left[left.len() - 1].0),
                    z
                )
            };
            if !s.is_empty() {
                s += &crate::t!(", ", "、");
            }
            s += &once;
        }
        if !self.is_jst() {
            if let Some(next) = self.next_after(now) {
                s += &crate::t!(" (next {} JST)", "(次は {} JST)", hms(secs_of(jst_wall(next).time())));
            }
        }
        s
    }
}

/// A moment as Japan's wall clock.
fn jst_wall(ms: u64) -> DateTime {
    wall(&TimeZone::get(DEFAULT_ZONE).unwrap_or(TimeZone::fixed(jiff::tz::offset(9))), ms)
}

/// A moment in Japan time with its date: "12月5日 09:00 JST" (for times not tied to a task).
pub fn jst_label(ms: u64) -> String {
    let w = jst_wall(ms);
    format!("{} {} JST", date_md(w.date()), hms(secs_of(w.time())))
}

/// Names people know for the zones most used; any other shows its IANA name.
pub fn zone_label(name: &str) -> String {
    let known: &[(&str, &str, &str)] = &[
        ("Europe/London", "London time", "ロンドン時間"),
        ("America/New_York", "New York time", "ニューヨーク時間"),
        ("America/Los_Angeles", "Los Angeles time", "ロサンゼルス時間"),
        ("America/Chicago", "Chicago time", "シカゴ時間"),
        ("Europe/Paris", "Paris time", "パリ時間"),
        ("Europe/Berlin", "Berlin time", "ベルリン時間"),
        ("Asia/Singapore", "Singapore time", "シンガポール時間"),
        ("Asia/Shanghai", "Shanghai time", "上海時間"),
        ("Asia/Seoul", "Seoul time", "ソウル時間"),
        ("Asia/Kolkata", "India time", "インド時間"),
        ("Australia/Sydney", "Sydney time", "シドニー時間"),
        ("UTC", "UTC", "UTC"),
    ];
    match known.iter().find(|(n, ..)| *n == name) {
        Some((_, en, ja)) => crate::t!("{}", "{}", if crate::i18n::lang() == crate::i18n::Lang::En { en } else { ja }),
        None => crate::t!("{} time", "{} 時間", name),
    }
}

/// "09:00", or "09:00:30" when the seconds are not zero.
fn hms(secs: u32) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if s == 0 {
        format!("{h:02}:{m:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

/// "every 15 min" / "15分ごと", "every 10 min 30 s" / "10分30秒ごと".
fn interval_text(secs: u32) -> String {
    let (m, s) = (secs / 60, secs % 60);
    if s == 0 && m % 60 == 0 {
        crate::t!("every {} h", "{}時間ごと", m / 60)
    } else if s == 0 {
        crate::t!("every {} min", "{}分ごと", m)
    } else {
        crate::t!("every {} min {} s", "{}分{}秒ごと", m, s)
    }
}

/// "12月5日" / "Dec 5".
pub fn date_md(d: Date) -> String {
    crate::t!("{} {}", "{}月{}日", if crate::i18n::lang() == crate::i18n::Lang::En { month_name(d.month()).to_string() } else { d.month().to_string() }, d.day())
}

/// "2027年1月9日" / "Jan 9, 2027".
fn date_ymd(d: Date) -> String {
    if crate::i18n::lang() == crate::i18n::Lang::En {
        format!("{} {}, {}", month_name(d.month()), d.day(), d.year())
    } else {
        format!("{}年{}月{}日", d.year(), d.month(), d.day())
    }
}

fn month_name(m: i8) -> &'static str {
    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][(m.clamp(1, 12) - 1) as usize]
}

fn day_name(w: Weekday) -> &'static str {
    let i = w.to_monday_zero_offset() as usize;
    if crate::i18n::lang() == crate::i18n::Lang::En {
        ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][i]
    } else {
        ["月", "火", "水", "木", "金", "土", "日"][i]
    }
}

/// Monday to Friday, and only those.
fn is_workdays(ws: &[Weekday]) -> bool {
    let mut v: Vec<i8> = ws.iter().map(|w| w.to_monday_zero_offset()).collect();
    v.sort();
    v.dedup();
    v == [0, 1, 2, 3, 4]
}

fn day_list(ws: &[Weekday]) -> String {
    ws.iter().map(|w| day_name(*w)).collect::<Vec<_>>().join(&crate::t!(", ", "・"))
}

/// Saturday and Sunday together read as "土日" / "weekends".
fn weekend_or_list(ws: &[Weekday]) -> String {
    let weekend = ws.contains(&Weekday::Saturday) && ws.contains(&Weekday::Sunday);
    let rest: Vec<Weekday> =
        ws.iter().copied().filter(|w| !weekend || !matches!(w, Weekday::Saturday | Weekday::Sunday)).collect();
    let mut out: Vec<String> = Vec::new();
    if weekend {
        out.push(crate::t!("weekends", "土日"));
    }
    if !rest.is_empty() {
        out.push(day_list(&rest));
    }
    out.join(&crate::t!(", ", "・"))
}

/// "12:00〜13:00", "土曜 22:00〜翌 02:00" / "Sat 22:00–02:00 next day".
fn span_text(s: &TimeSpan) -> String {
    let days = if s.weekdays.is_empty() { String::new() } else { crate::t!("{} ", "{}曜 ", day_list(&s.weekdays)) };
    if s.from <= s.to {
        crate::t!("{}{}–{}", "{}{}〜{}", days, hms(s.from), hms(s.to))
    } else {
        crate::t!("{}{}–{} next day", "{}{}〜翌 {}", days, hms(s.from), hms(s.to))
    }
}

/// "12月24日 18:00", "12月24日 18:00〜23:00", "12月24日 22:00〜12月25日 02:00".
fn at_span_text(a: DateTime, b: DateTime) -> String {
    let at = |dt: DateTime| format!("{} {}", date_md(dt.date()), hms(secs_of(dt.time())));
    if a == b {
        at(a)
    } else if a.date() == b.date() {
        crate::t!("{}–{}", "{}〜{}", at(a), hms(secs_of(b.time())))
    } else {
        crate::t!("{}–{}", "{}〜{}", at(a), at(b))
    }
}

fn month_day_list(ds: &[u32]) -> String {
    ds.iter().map(|d| crate::t!("{}", "{}日", d)).collect::<Vec<_>>().join(&crate::t!(", ", "・"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Lang};

    /// A wall clock in `zone` → epoch ms. Takes "2026-12-04 09:00" or "2026-12-04 09:00:30".
    fn at(zone: &str, s: &str) -> u64 {
        let (d, t) = s.split_once(' ').unwrap();
        moment(&TimeZone::get(zone).unwrap(), civil(parse_date(d).unwrap(), parse_hms(t).unwrap())).unwrap()
    }
    fn t(s: &str) -> u64 {
        at(DEFAULT_ZONE, s)
    }
    /// A UTC wall clock → epoch ms (for checking where a zone's runs land).
    fn utc(s: &str) -> u64 {
        at("UTC", s)
    }
    fn when(j: serde_json::Value) -> Timing {
        serde_json::from_value::<When>(j).unwrap().timing().unwrap()
    }

    #[test]
    fn daily_skips_weekends_and_dates() {
        // 2026-12-04 is a Friday
        let w = when(serde_json::json!({"every":[{"time":"09:00"}],"except_weekdays":["sat","sun"],"except_dates":["2026-12-07"]}));
        assert_eq!(w.next_after(t("2026-12-04 08:59")), Some(t("2026-12-04 09:00")));
        assert_eq!(w.next_after(t("2026-12-04 09:00")), Some(t("2026-12-08 09:00")), "Sat, Sun and the 7th are skipped");
        with(Lang::Ja, || assert_eq!(w.describe(t("2026-12-04 08:00")), "毎日 09:00 JST(土日・12月7日を除く)"));
        with(Lang::En, || assert_eq!(w.describe(t("2026-12-04 08:00")), "daily 09:00 JST (except weekends, Dec 7)"));
    }

    #[test]
    fn weekdays_month_days_and_intervals() {
        let w = when(serde_json::json!({"every":[{"time":"09:00","weekdays":["fri","mon"]},{"time":"12:00","month_days":[15,1]}]}));
        assert_eq!(w.next_after(t("2026-12-04 09:00")), Some(t("2026-12-07 09:00")));
        assert_eq!(w.next_after(t("2026-12-14 10:00")), Some(t("2026-12-15 12:00")));
        with(Lang::Ja, || assert_eq!(w.describe(0), "毎週 月・金 09:00 JST、毎月 1日・15日 12:00 JST"));
        let i = when(serde_json::json!({"every":[{"minutes":30,"from":"09:00","to":"18:00"}]}));
        assert_eq!(i.next_after(t("2026-12-04 17:45")), Some(t("2026-12-04 18:00")));
        assert_eq!(i.next_after(t("2026-12-04 18:00")), Some(t("2026-12-05 09:00")));
        with(Lang::Ja, || assert_eq!(i.describe(0), "30分ごと(09:00〜18:00 JST)"));
    }

    #[test]
    fn seconds_are_kept_and_shown_only_when_not_zero() {
        let w = when(serde_json::json!({"at":["2026-12-05 09:00:30"],"every":[{"seconds":630,"from":"09:00","to":"09:30"}]}));
        assert_eq!(w.next_after(t("2026-12-05 09:00")), Some(t("2026-12-05 09:00:30")));
        assert_eq!(w.next_after(t("2026-12-05 09:00:30")), Some(t("2026-12-05 09:10:30")));
        with(Lang::Ja, || {
            assert_eq!(w.describe(t("2026-12-04 00:00")), "10分30秒ごと(09:00〜09:30 JST)、12月5日 09:00:30 JST");
            assert_eq!(w.run_label(t("2026-12-05 09:00:30")), "12月5日 09:00:30 JST");
            assert_eq!(w.run_label(t("2026-12-05 09:10")), "12月5日 09:10 JST");
        });
        let bad = |j: serde_json::Value| serde_json::from_value::<When>(j).unwrap().timing().is_err();
        assert!(bad(serde_json::json!({"every":[{"seconds":59}]})), "shorter than a minute");
        assert!(bad(serde_json::json!({"every":[{"minutes":0}]})));
        assert!(!bad(serde_json::json!({"every":[{"seconds":60}]})));
        assert!(bad(serde_json::json!({"every":[{"minutes":10,"seconds":600}]})));
    }

    #[test]
    fn given_times_any_number_with_repeats_and_the_year_end() {
        let w = when(serde_json::json!({"at":["2026-12-31 23:30","2027-01-01 00:10"]}));
        assert_eq!(w.next_after(t("2026-12-31 23:30")), Some(t("2027-01-01 00:10")));
        assert!(w.finished(t("2027-01-01 00:10")));
        assert!(!w.finished(t("2027-01-01 00:09")));
        with(Lang::Ja, || assert_eq!(w.describe(t("2026-12-04 00:00")), "12月31日 23:30・2027年1月1日 00:10 JST"));
        // Past ones are not listed; four or more read as the next, how many more, and the last
        let many = when(serde_json::json!({"at":["2026-12-05 09:00","2026-12-12 09:00","2026-12-19 09:00","2026-12-26 09:00","2026-11-01 09:00"]}));
        with(Lang::Ja, || assert_eq!(many.describe(t("2026-12-04 00:00")), "12月5日 09:00 JST ほか3回(最後は 12月26日 09:00 JST)"));
        with(Lang::Ja, || assert_eq!(many.describe(t("2026-12-06 00:00")), "12月12日 09:00・12月19日 09:00・12月26日 09:00 JST"));
        // Both kinds in one task; exceptions only hold back the repeats
        let both = when(serde_json::json!({"at":["2026-12-06 15:00"],"every":[{"time":"09:00"}],"except_weekdays":["sat","sun"]}));
        assert_eq!(both.next_after(t("2026-12-05 00:00")), Some(t("2026-12-06 15:00")), "a given Sunday still runs");
        assert_eq!(both.next_after(t("2026-12-06 15:00")), Some(t("2026-12-07 09:00")));
        assert!(!both.finished(t("2027-06-01 00:00")), "a task with repeats never finishes");
        with(Lang::Ja, || assert_eq!(both.describe(t("2026-12-05 00:00")), "毎日 09:00 JST(土日を除く)、12月6日 15:00 JST"));
    }

    #[test]
    fn missed_runs_are_counted_with_the_latest() {
        let w = when(serde_json::json!({"every":[{"time":"09:00"},{"time":"18:00"}]}));
        assert_eq!(w.due(t("2026-12-04 08:00"), t("2026-12-05 10:00")), Some((3, t("2026-12-05 09:00"))));
        assert_eq!(w.due(t("2026-12-04 09:00"), t("2026-12-04 17:59")), None);
    }

    #[test]
    fn bad_input_is_refused_with_a_reason() {
        let bad = |j: serde_json::Value| serde_json::from_value::<When>(j).map_err(|e| e.to_string()).and_then(|w| w.timing().map(|_| ()));
        assert!(bad(serde_json::json!({})).is_err());
        assert!(bad(serde_json::json!({"at":["12/5 9:00"]})).is_err());
        assert!(bad(serde_json::json!({"at":["2026-12-05 9:00"]})).is_err());
        assert!(bad(serde_json::json!({"every":[{"time":"25:00"}]})).is_err());
        assert!(bad(serde_json::json!({"every":[{"time":"09:00","weekdays":["xyz"]}]})).is_err());
        assert!(bad(serde_json::json!({"every":[{"time":"09:00","hourly":true}]})).is_err(), "unknown fields are refused");
        assert!(bad(serde_json::json!({"every":[{"time":"09:00"}],"time_zone":"Mars/Olympus"})).is_err());
        let all = serde_json::json!({"every":[{"time":"09:00"}],"except_weekdays":["mon","tue","wed","thu","fri","sat","sun"]});
        assert!(bad(all).is_err(), "no day left for the repeats");
        // Exceptions do not hold back given times, so they alone are fine
        assert!(bad(serde_json::json!({"at":["2026-12-06 09:00"],"except_weekdays":["mon","tue","wed","thu","fri","sat","sun"]})).is_ok());
    }

    #[test]
    fn no_zone_is_japan_time() {
        let w = when(serde_json::json!({"every":[{"time":"09:00"}]}));
        assert!(w.is_jst());
        // 2026-12-04 09:00 JST = 00:00 UTC
        assert_eq!(w.next_after(utc("2026-12-03 23:00")), Some(utc("2026-12-04 00:00")));
    }

    #[test]
    fn london_keeps_its_own_wall_clock_across_summer_time() {
        let w = when(serde_json::json!({"every":[{"time":"09:00"}],"time_zone":"Europe/London"}));
        // Winter: 09:00 GMT = 18:00 JST; summer: 09:00 BST = 08:00 UTC = 17:00 JST
        assert_eq!(w.next_after(utc("2026-12-04 00:00")), Some(utc("2026-12-04 09:00")));
        assert_eq!(w.next_after(utc("2027-06-01 00:00")), Some(utc("2027-06-01 08:00")));
        with(Lang::Ja, || {
            assert_eq!(w.describe(utc("2026-12-04 00:00")), "毎日 09:00 ロンドン時間(次は 18:00 JST)");
            assert_eq!(w.describe(utc("2027-06-01 00:00")), "毎日 09:00 ロンドン時間(次は 17:00 JST)", "the next run's JST moves with summer time");
            assert_eq!(w.run_label(utc("2026-12-05 09:00")), "12月5日 09:00 ロンドン時間(18:00 JST)");
            assert_eq!(w.time_label(utc("2026-12-05 09:00")), "09:00 ロンドン時間(18:00 JST)");
            assert_eq!(w.late_label(utc("2026-12-05 10:12")), "10:12 ロンドン時間・19:12 JST");
        });
        with(Lang::En, || assert_eq!(w.run_label(utc("2026-12-05 09:00")), "Dec 5 09:00 London time (18:00 JST)"));
    }

    #[test]
    fn a_skipped_wall_time_runs_once_just_after_and_a_repeated_one_once() {
        // London 2027-03-28: 01:00 GMT jumps to 02:00 BST, so 01:30 does not exist
        let spring = when(serde_json::json!({"every":[{"time":"01:30"}],"time_zone":"Europe/London"}));
        assert_eq!(spring.next_after(utc("2027-03-27 12:00")), Some(utc("2027-03-28 01:30")), "moved forward by the hour: 02:30 BST");
        assert_eq!(spring.due(utc("2027-03-27 12:00"), utc("2027-03-28 12:00")).map(|(n, _)| n), Some(1));
        // London 2026-10-25: 02:00 BST goes back to 01:00 GMT, so 01:30 comes twice; only the first runs
        let fall = when(serde_json::json!({"every":[{"time":"01:30"}],"time_zone":"Europe/London"}));
        assert_eq!(fall.next_after(utc("2026-10-24 12:00")), Some(utc("2026-10-25 00:30")), "the first 01:30, still BST");
        assert_eq!(fall.due(utc("2026-10-24 12:00"), utc("2026-10-25 12:00")).map(|(n, _)| n), Some(1));
        // New York 2027-03-14: 02:00 EST jumps to 03:00 EDT
        let ny = when(serde_json::json!({"at":["2027-03-14 02:15"],"time_zone":"America/New_York"}));
        assert_eq!(ny.next_after(utc("2027-03-13 00:00")), Some(utc("2027-03-14 07:15")), "03:15 EDT");
    }

    #[test]
    fn intervals_count_on_the_zone_clock_across_a_change() {
        // Every hour 00:00–03:00 London on 2027-03-28: 00:00 GMT, 01:00 (skipped → 02:00 BST), 02:00 BST, 03:00 BST
        let w = when(serde_json::json!({"every":[{"minutes":60,"from":"00:00","to":"03:00"}],"time_zone":"Europe/London"}));
        let (n, last) = w.due(utc("2027-03-27 23:30"), utc("2027-03-28 05:00")).unwrap();
        assert_eq!(n, 3, "the skipped 01:00 and the real 02:00 are the same moment and run once");
        assert_eq!(last, utc("2027-03-28 02:00"));
        // Fall back: 00:00 BST, 01:00 BST (first), 02:00 GMT, 03:00 GMT
        let (n, _) = w.due(utc("2026-10-24 22:00"), utc("2026-10-25 04:00")).unwrap();
        assert_eq!(n, 4);
    }

    #[test]
    fn exceptions_use_the_zone_date() {
        // Sunday 2026-12-06 in London starts at 09:00 JST; the 08:30 London run that day is skipped
        let w = when(serde_json::json!({"every":[{"time":"08:30"}],"except_weekdays":["sun"],"except_dates":["2026-12-08"],"time_zone":"Europe/London"}));
        assert_eq!(w.next_after(utc("2026-12-05 09:00")), Some(utc("2026-12-07 08:30")));
        assert_eq!(w.next_after(utc("2026-12-07 08:30")), Some(utc("2026-12-09 08:30")), "the 8th London date is skipped");
    }

    #[test]
    fn a_long_stop_counts_every_missed_minute() {
        let w = when(serde_json::json!({"every":[{"minutes":1}]}));
        let (n, last) = w.due(t("2026-01-01 00:00"), t("2027-01-01 00:00")).unwrap();
        assert_eq!(n, 365 * 24 * 60);
        assert_eq!(last, t("2027-01-01 00:00"));
    }

    #[test]
    fn time_ranges_are_skipped_with_both_ends() {
        let w = when(serde_json::json!({"every":[{"minutes":30,"from":"11:00","to":"14:00"}],"except_times":[{"from":"12:00","to":"13:00"}]}));
        assert_eq!(w.next_after(t("2026-12-04 11:30")), Some(t("2026-12-04 13:30")), "12:00, 12:30 and 13:00 are skipped");
        // A span into the next day, on the day it starts
        let w = when(serde_json::json!({"every":[{"minutes":60}],"except_times":[{"from":"22:00","to":"02:00","weekdays":["sat"]}]}));
        // 2026-12-05 is a Saturday
        assert_eq!(w.next_after(t("2026-12-05 21:30")), Some(t("2026-12-06 03:00")));
        assert_eq!(w.next_after(t("2026-12-04 21:30")), Some(t("2026-12-04 22:00")), "Friday night is not in it");
        assert_eq!(w.next_after(t("2026-12-07 00:30")), Some(t("2026-12-07 01:00")), "Sunday night is not in it");
    }

    #[test]
    fn given_times_and_spans_are_skipped_but_named_times_still_run() {
        let w = when(serde_json::json!({
            "at":["2026-12-24 18:00"],
            "every":[{"minutes":60}],
            "except_at":["2026-12-24 10:00",{"from":"2026-12-24 17:00","to":"2026-12-24 23:00"}]
        }));
        assert_eq!(w.next_after(t("2026-12-24 09:30")), Some(t("2026-12-24 11:00")));
        assert_eq!(w.next_after(t("2026-12-24 16:30")), Some(t("2026-12-24 18:00")), "the given time runs");
        assert_eq!(w.next_after(t("2026-12-24 18:00")), Some(t("2026-12-25 00:00")));
        let bad = serde_json::from_value::<When>(serde_json::json!({"every":[{"time":"09:00"}],"except_at":[{"from":"2026-12-24 18:00","to":"2026-12-24 17:00"}]}))
            .unwrap()
            .timing();
        assert!(bad.unwrap_err().contains("before"));
    }

    #[test]
    fn a_rule_the_exceptions_cover_is_found() {
        let w = when(serde_json::json!({"every":[{"time":"12:30"},{"time":"09:00"}],"except_times":[{"from":"12:00","to":"13:00"}]}));
        assert_eq!(w.rules_never_running(t("2026-12-04 00:00")), vec![1]);
    }

    #[test]
    fn exceptions_read_the_time_as_written_across_a_gap() {
        // London 2027-03-28: 01:00 → 02:00. That day's 01:30 run would move to 02:30; its exception is
        // written as 01:30 and still skips it
        let w = when(serde_json::json!({"every":[{"time":"01:30"}],"except_at":["2027-03-28 01:30"],"time_zone":"Europe/London"}));
        assert_eq!(w.next_after(utc("2027-03-27 12:00")), Some(utc("2027-03-29 00:30")), "the next day's 01:30 BST");
    }

    #[test]
    fn the_list_shows_time_exceptions() {
        let w = when(serde_json::json!({
            "every":[{"time":"09:00"}],
            "except_weekdays":["sat","sun"],
            "except_times":[{"from":"12:00","to":"13:00"},{"from":"22:00","to":"02:00","weekdays":["sat"]}],
            "except_at":["2026-12-24 18:00",{"from":"2026-12-24 18:00","to":"2026-12-24 23:00"}]
        }));
        with(Lang::Ja, || {
            assert_eq!(
                w.describe(t("2026-12-04 00:00")),
                "毎日 09:00 JST(土日・12:00〜13:00・土曜 22:00〜翌 02:00・12月24日 18:00・12月24日 18:00〜23:00を除く)"
            )
        });
    }

    #[test]
    fn short_when_for_automatic_names() {
        with(Lang::Ja, || {
            assert_eq!(when(serde_json::json!({"every":[{"time":"09:00"}]})).short_when(0), "毎日 09:00");
            assert_eq!(when(serde_json::json!({"every":[{"time":"09:00","weekdays":["mon","fri"]}]})).short_when(0), "毎週 月・金 09:00");
            assert_eq!(when(serde_json::json!({"every":[{"minutes":30}]})).short_when(0), "30分ごと");
            assert_eq!(when(serde_json::json!({"at":["2026-12-05 09:00"]})).short_when(0), "12月5日 09:00");
            assert_eq!(when(serde_json::json!({"every":[{"time":"09:00"}],"time_zone":"Europe/London"})).short_when(0), "毎日 09:00 ロンドン時間");
        });
    }
}
