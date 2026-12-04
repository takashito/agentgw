//! When a scheduled task runs: the times an agent gives (`schedule_add`'s `when`), read into a [`Timing`]
//! that answers "the next run after this moment" and "the runs missed between two moments".
//!
//! Every time is Japan time (UTC+9, no daylight saving), taken and shown as a wall clock. Pure: no
//! clock, no files, so the tests can walk any calendar.

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Weekday};
use serde::{Deserialize, Serialize};

const JST_MS: i64 = 9 * 3_600_000;
/// The shortest interval accepted for `minutes`.
pub const MIN_INTERVAL_MINUTES: u32 = 10;
/// How far ahead a run is looked for: a rule that never matches within this ends the task.
const LOOK_AHEAD_DAYS: i64 = 400;

/// `when` as the agent writes it. Kept as given in schedules.json; [`When::timing`] checks it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct When {
    /// One-off runs, `"2026-12-05 09:00"`.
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
}

/// One repeating rule: at `time` (every day, or on `weekdays`, or on `month_days`), or every `minutes`
/// between `from` and `to`.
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
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Rule {
    At { time: NaiveTime, weekdays: Vec<Weekday>, month_days: Vec<u32> },
    Interval { minutes: u32, from: NaiveTime, to: NaiveTime, weekdays: Vec<Weekday> },
}

/// A checked [`When`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timing {
    once: Vec<NaiveDateTime>,
    rules: Vec<Rule>,
    except_weekdays: Vec<Weekday>,
    except_dates: Vec<NaiveDate>,
}

/// Japan wall clock → epoch ms.
pub fn to_ms(t: NaiveDateTime) -> u64 {
    (t.and_utc().timestamp_millis() - JST_MS).max(0) as u64
}

/// Epoch ms → Japan wall clock, to the minute.
pub fn from_ms(ms: u64) -> NaiveDateTime {
    let t = chrono::DateTime::from_timestamp_millis(ms as i64 + JST_MS).unwrap_or_default().naive_utc();
    t.with_second(0).and_then(|t| t.with_nanosecond(0)).unwrap_or(t)
}

fn parse_time(s: &str) -> Result<NaiveTime, String> {
    NaiveTime::parse_from_str(s.trim(), "%H:%M").map_err(|_| format!("`{s}` is not a time like 09:00"))
}

fn parse_date(s: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").map_err(|_| format!("`{s}` is not a date like 2026-12-31"))
}

fn parse_weekday(s: &str) -> Result<Weekday, String> {
    let w = s.trim().to_lowercase();
    Ok(match w.as_str() {
        "mon" | "monday" | "月" => Weekday::Mon,
        "tue" | "tuesday" | "火" => Weekday::Tue,
        "wed" | "wednesday" | "水" => Weekday::Wed,
        "thu" | "thursday" | "木" => Weekday::Thu,
        "fri" | "friday" | "金" => Weekday::Fri,
        "sat" | "saturday" | "土" => Weekday::Sat,
        "sun" | "sunday" | "日" => Weekday::Sun,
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
    out.sort_by_key(|w| w.num_days_from_monday());
    Ok(out)
}

impl When {
    /// Check it. The error says what is wrong, for the agent (English).
    pub fn timing(&self) -> Result<Timing, String> {
        if self.at.is_empty() && self.every.is_empty() {
            return Err("`when` needs `at` (one-off times) or `every` (repeating times)".into());
        }
        let mut once = Vec::new();
        for s in &self.at {
            let t = NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M")
                .map_err(|_| format!("`{s}` is not a time like 2026-12-05 09:00 (Japan time)"))?;
            once.push(t);
        }
        once.sort();
        once.dedup();
        let mut rules = Vec::new();
        for e in &self.every {
            let days = weekdays(&e.weekdays)?;
            if e.month_days.iter().any(|d| !(1..=31).contains(d)) {
                return Err("`month_days` are 1 … 31".into());
            }
            match (e.time.as_deref(), e.minutes) {
                (Some(_), Some(_)) => return Err("an `every` rule has either `time` or `minutes`, not both".into()),
                (None, None) => return Err("an `every` rule needs `time` (\"09:00\") or `minutes`".into()),
                (Some(time), None) => {
                    if e.from.is_some() || e.to.is_some() {
                        return Err("`from` and `to` go with `minutes`".into());
                    }
                    if !days.is_empty() && !e.month_days.is_empty() {
                        return Err("an `every` rule has `weekdays` or `month_days`, not both".into());
                    }
                    let mut month_days = e.month_days.clone();
                    month_days.sort();
                    month_days.dedup();
                    rules.push(Rule::At { time: parse_time(time)?, weekdays: days, month_days });
                }
                (None, Some(minutes)) => {
                    if minutes < MIN_INTERVAL_MINUTES || minutes > 24 * 60 {
                        return Err(format!("`minutes` is {MIN_INTERVAL_MINUTES} … 1440"));
                    }
                    if !e.month_days.is_empty() {
                        return Err("`month_days` goes with `time`".into());
                    }
                    let from = e.from.as_deref().map(parse_time).transpose()?.unwrap_or(NaiveTime::MIN);
                    let to = e.to.as_deref().map(parse_time).transpose()?.unwrap_or_else(|| NaiveTime::from_hms_opt(23, 59, 0).unwrap());
                    if to < from {
                        return Err("`to` is before `from`".into());
                    }
                    rules.push(Rule::Interval { minutes, from, to, weekdays: days });
                }
            }
        }
        let except_weekdays = weekdays(&self.except_weekdays)?;
        let mut except_dates = self.except_dates.iter().map(|s| parse_date(s)).collect::<Result<Vec<_>, _>>()?;
        except_dates.sort();
        except_dates.dedup();
        Ok(Timing { once, rules, except_weekdays, except_dates })
    }
}

impl Timing {
    fn day_excepted(&self, d: NaiveDate) -> bool {
        self.except_weekdays.contains(&d.weekday()) || self.except_dates.contains(&d)
    }

    /// The repeating runs on day `d`, in order.
    fn runs_on(&self, d: NaiveDate) -> Vec<NaiveDateTime> {
        if self.day_excepted(d) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for r in &self.rules {
            match r {
                Rule::At { time, weekdays, month_days } => {
                    let day_ok = (weekdays.is_empty() || weekdays.contains(&d.weekday()))
                        && (month_days.is_empty() || month_days.contains(&d.day()));
                    if day_ok {
                        out.push(d.and_time(*time));
                    }
                }
                Rule::Interval { minutes, from, to, weekdays } => {
                    if !weekdays.is_empty() && !weekdays.contains(&d.weekday()) {
                        continue;
                    }
                    let mut t = d.and_time(*from);
                    let end = d.and_time(*to);
                    while t <= end {
                        out.push(t);
                        t += Duration::minutes(*minutes as i64);
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The first run strictly after `after` (Japan wall clock), or None when there is none left.
    pub fn next_after(&self, after: NaiveDateTime) -> Option<NaiveDateTime> {
        let once = self.once.iter().copied().find(|t| *t > after);
        let mut repeat = None;
        if !self.rules.is_empty() {
            let mut d = after.date();
            for _ in 0..=LOOK_AHEAD_DAYS {
                if let Some(t) = self.runs_on(d).into_iter().find(|t| *t > after) {
                    repeat = Some(t);
                    break;
                }
                d = d.succ_opt()?;
            }
        }
        match (once, repeat) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// The runs due in `(after, upto]`: how many, and the latest of them.
    pub fn due(&self, after: NaiveDateTime, upto: NaiveDateTime) -> Option<(usize, NaiveDateTime)> {
        let mut n = 0;
        let mut last = None;
        let mut at = after;
        // Bounded: a 10-minute rule over a year is ~52k steps
        while let Some(t) = self.next_after(at) {
            if t > upto || n > 100_000 {
                break;
            }
            n += 1;
            last = Some(t);
            at = t;
        }
        last.map(|t| (n, t))
    }

    /// Whether every run is in the past: only one-off times, all at or before `now`.
    pub fn finished(&self, now: NaiveDateTime) -> bool {
        self.next_after(now).is_none()
    }

    /// The task's times for the list, in the current language: "毎日 09:00 JST(土日を除く)".
    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for r in &self.rules {
            parts.push(match r {
                Rule::At { time, weekdays, month_days } if !weekdays.is_empty() => {
                    crate::t!("every {} {} JST", "毎週 {} {} JST", day_list(weekdays), hm(*time))
                }
                Rule::At { time, month_days, .. } if !month_days.is_empty() => {
                    crate::t!("monthly on the {} at {} JST", "毎月 {} {} JST", month_day_list(month_days), hm(*time))
                }
                Rule::At { time, .. } => crate::t!("daily {} JST", "毎日 {} JST", hm(*time)),
                Rule::Interval { minutes, from, to, weekdays } => {
                    let span = if *from == NaiveTime::MIN && *to == NaiveTime::from_hms_opt(23, 59, 0).unwrap() {
                        String::new()
                    } else {
                        crate::t!(" ({}–{} JST)", "({}〜{} JST)", hm(*from), hm(*to))
                    };
                    let days = if weekdays.is_empty() {
                        String::new()
                    } else {
                        crate::t!(" on {}", " {}", day_list(weekdays))
                    };
                    crate::t!("every {} min{}{}", "{}分ごと{}{}", minutes, days, span)
                }
            });
        }
        let mut s = parts.join(&crate::t!(", ", "、"));
        if !self.rules.is_empty() {
            let mut ex: Vec<String> = Vec::new();
            if !self.except_weekdays.is_empty() {
                ex.push(weekend_or_list(&self.except_weekdays));
            }
            ex.extend(self.except_dates.iter().map(|d| date_md(*d)));
            if !ex.is_empty() {
                s += &crate::t!(" (except {})", "({}を除く)", ex.join(&crate::t!(", ", "・")));
            }
        }
        let once: Vec<String> = self.once.iter().map(|t| format!("{} {} JST", date_md(t.date()), hm(t.time()))).collect();
        if !once.is_empty() {
            if !s.is_empty() {
                s += &crate::t!(", ", "、");
            }
            s += &crate::t!("{} (once)", "{}(1回)", once.join(&crate::t!(", ", "、")));
        }
        s
    }
}

fn hm(t: NaiveTime) -> String {
    format!("{:02}:{:02}", t.hour(), t.minute())
}

/// "12月5日" / "Dec 5".
pub fn date_md(d: NaiveDate) -> String {
    crate::t!("{} {}", "{}月{}日", if crate::i18n::lang() == crate::i18n::Lang::En { d.format("%b").to_string() } else { d.month().to_string() }, d.day())
}

/// A run's time as the headings show it: "12月5日 09:00 JST".
pub fn run_label(t: NaiveDateTime) -> String {
    format!("{} {} JST", date_md(t.date()), hm(t.time()))
}

/// A run's clock time alone: "09:00 JST".
pub fn time_label(t: NaiveDateTime) -> String {
    format!("{} JST", hm(t.time()))
}

fn day_name(w: Weekday) -> &'static str {
    if crate::i18n::lang() == crate::i18n::Lang::En {
        match w {
            Weekday::Mon => "Mon",
            Weekday::Tue => "Tue",
            Weekday::Wed => "Wed",
            Weekday::Thu => "Thu",
            Weekday::Fri => "Fri",
            Weekday::Sat => "Sat",
            Weekday::Sun => "Sun",
        }
    } else {
        match w {
            Weekday::Mon => "月",
            Weekday::Tue => "火",
            Weekday::Wed => "水",
            Weekday::Thu => "木",
            Weekday::Fri => "金",
            Weekday::Sat => "土",
            Weekday::Sun => "日",
        }
    }
}

fn day_list(ws: &[Weekday]) -> String {
    ws.iter().map(|w| day_name(*w)).collect::<Vec<_>>().join(&crate::t!(", ", "・"))
}

/// Saturday and Sunday together read as "土日" / "weekends".
fn weekend_or_list(ws: &[Weekday]) -> String {
    let weekend = ws.contains(&Weekday::Sat) && ws.contains(&Weekday::Sun);
    let rest: Vec<Weekday> = ws.iter().copied().filter(|w| !weekend || !matches!(w, Weekday::Sat | Weekday::Sun)).collect();
    let mut out: Vec<String> = Vec::new();
    if weekend {
        out.push(crate::t!("weekends", "土日"));
    }
    if !rest.is_empty() {
        out.push(day_list(&rest));
    }
    out.join(&crate::t!(", ", "・"))
}

fn month_day_list(ds: &[u32]) -> String {
    ds.iter().map(|d| crate::t!("{}", "{}日", d)).collect::<Vec<_>>().join(&crate::t!(", ", "・"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Lang};

    fn t(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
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
        with(Lang::Ja, || assert_eq!(w.describe(), "毎日 09:00 JST(土日・12月7日を除く)"));
        with(Lang::En, || assert_eq!(w.describe(), "daily 09:00 JST (except weekends, Dec 7)"));
    }

    #[test]
    fn approved_list_wording() {
        let w = when(serde_json::json!({"every":[{"time":"09:00"}],"except_weekdays":["sun","sat"]}));
        with(Lang::Ja, || assert_eq!(w.describe(), "毎日 09:00 JST(土日を除く)"));
    }

    #[test]
    fn weekdays_month_days_and_intervals() {
        let w = when(serde_json::json!({"every":[{"time":"09:00","weekdays":["fri","mon"]},{"time":"12:00","month_days":[15,1]}]}));
        assert_eq!(w.next_after(t("2026-12-04 09:00")), Some(t("2026-12-07 09:00")));
        assert_eq!(w.next_after(t("2026-12-14 10:00")), Some(t("2026-12-15 12:00")));
        with(Lang::Ja, || assert_eq!(w.describe(), "毎週 月・金 09:00 JST、毎月 1日・15日 12:00 JST"));
        let i = when(serde_json::json!({"every":[{"minutes":30,"from":"09:00","to":"18:00"}]}));
        assert_eq!(i.next_after(t("2026-12-04 17:45")), Some(t("2026-12-04 18:00")));
        assert_eq!(i.next_after(t("2026-12-04 18:00")), Some(t("2026-12-05 09:00")));
        with(Lang::Ja, || assert_eq!(i.describe(), "30分ごと(09:00〜18:00 JST)"));
    }

    #[test]
    fn one_off_times_and_the_year_end() {
        let w = when(serde_json::json!({"at":["2026-12-31 23:30","2027-01-01 00:10"]}));
        assert_eq!(w.next_after(t("2026-12-31 23:30")), Some(t("2027-01-01 00:10")));
        assert!(w.finished(t("2027-01-01 00:10")));
        assert!(!w.finished(t("2027-01-01 00:09")));
        with(Lang::Ja, || assert_eq!(w.describe(), "12月31日 23:30 JST、1月1日 00:10 JST(1回)"));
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
        assert!(bad(serde_json::json!({"every":[{"minutes":5}]})).is_err());
        assert!(bad(serde_json::json!({"every":[{"time":"25:00"}]})).is_err());
        assert!(bad(serde_json::json!({"every":[{"time":"09:00","weekdays":["xyz"]}]})).is_err());
        assert!(bad(serde_json::json!({"every":[{"time":"09:00","hourly":true}]})).is_err(), "unknown fields are refused");
    }

    #[test]
    fn epoch_round_trip_is_japan_time() {
        // 2026-12-04 00:00 UTC = 09:00 JST
        let ms = 1_796_342_400_000u64;
        assert_eq!(from_ms(ms), t("2026-12-04 09:00"));
        assert_eq!(to_ms(t("2026-12-04 09:00")), ms);
    }
}
