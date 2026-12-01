//! Provider periods and the Hub's daily ledger use independent calendars.
use chrono::{
    DateTime, Duration, Local, Months, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone, Timelike, Utc,
};
use chrono_tz::Tz;

pub(crate) fn validate(zone: Option<&str>, reset: Option<&str>, base: Option<u16>) -> Option<&'static str> {
    if zone.is_some_and(|z| !z.is_empty() && z.parse::<Tz>().is_err()) {
        return Some("商家时区必须是有效的 IANA 时区名称");
    }
    if reset.is_some_and(|s| s.len() != 8 || parse_clock(s).is_none()) {
        return Some("重置时刻必须为 HH:MM:SS");
    }
    if base.is_some_and(|b| !matches!(b, 1000 | 1024)) {
        return Some("每级流量单位必须为 1000 或 1024");
    }
    None
}

fn parse_clock(clock: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(clock, "%H:%M:%S")
        .ok()
        .filter(|t| t.nanosecond() == 0 && t.to_string() == clock)
}

#[derive(Clone, Copy)]
pub(super) struct Period {
    pub(super) date: NaiveDate,
    pub(super) start: DateTime<Local>,
}

fn in_zone<T: TimeZone>(zone: T, now: DateTime<Utc>, day: u32, time: NaiveTime) -> Period {
    let today = now.with_timezone(&zone).date_naive();
    let mut date = super::period_start(today, day);
    let mut start = boundary(&zone, date.and_time(time)).expect("contemporary billing boundary");
    if now < start {
        date = super::period_start(date.pred_opt().expect("billing dates are contemporary"), day);
        start = boundary(&zone, date.and_time(time)).expect("contemporary billing boundary");
    }
    Period { date, start: start.with_timezone(&Local) }
}

// A repeated clock time means the first occurrence. A non-existent time means
// the first real instant after the DST gap, including zones that skip a whole day.
fn boundary<T: TimeZone>(zone: &T, local: NaiveDateTime) -> Option<DateTime<Utc>> {
    let resolve =
        |seconds| zone.from_local_datetime(&local.checked_add_signed(Duration::seconds(seconds))?).earliest();
    if let Some(value) = resolve(0) {
        return Some(value.with_timezone(&Utc));
    }
    let (mut left, mut right) = (0, 1);
    while resolve(right).is_none() {
        // Even a whole skipped civil day fits here. At chrono's date limits a
        // persisted expiry may have no representable instant at all.
        if right >= 2 * 86_400 {
            return None;
        }
        right *= 2;
    }
    while left + 1 < right {
        let mid = (left + right) / 2;
        if resolve(mid).is_none() {
            left = mid
        } else {
            right = mid
        }
    }
    resolve(right).map(|v| v.with_timezone(&Utc))
}

pub(crate) struct Expiry {
    pub(crate) days: Option<i64>,
    pub(crate) end: Option<i64>,
    pub(crate) start: Option<i64>,
    // Existing themes consume a UTC offset at valuation time, including DST.
    pub(crate) offset: String,
}

pub(crate) fn expiry(node: &super::Node, now: DateTime<Local>) -> Expiry {
    fn in_zone<T: TimeZone>(node: &super::Node, now: DateTime<T>) -> Expiry {
        let date = (!node.permanent)
            .then_some(node.expires_at.as_deref())
            .flatten()
            .and_then(|s| s.parse::<NaiveDate>().ok());
        let months = match node.billing_cycle.as_str() {
            "monthly" => 1,
            "quarterly" => 3,
            "semiannual" => 6,
            "yearly" => 12,
            "biennial" => 24,
            "triennial" => 36,
            _ => 0,
        };
        let midnight =
            |d: NaiveDate| boundary(&now.timezone(), d.and_time(NaiveTime::MIN)).map(|t| t.timestamp());
        let end = date.and_then(midnight);
        let start = if months == 0 {
            end
        } else {
            date.and_then(|d| d.checked_sub_months(Months::new(months))).and_then(midnight)
        };
        Expiry {
            days: date.map(|d| (d - now.date_naive()).num_days()),
            end,
            start,
            offset: now.offset().fix().to_string(),
        }
    }
    match node.traffic_timezone.parse::<Tz>() {
        Ok(tz) => in_zone(node, now.with_timezone(&tz)),
        Err(_) => in_zone(node, now),
    }
}

pub(super) fn period(now: DateTime<Utc>, day: u32, clock: &str, zone: &str) -> Period {
    let time = if clock == "00:00:00" { NaiveTime::MIN } else { parse_clock(clock).unwrap_or_default() };
    if zone.is_empty() {
        return in_zone(Local, now, day, time);
    }
    match zone.parse::<Tz>() {
        Ok(tz) => in_zone(tz, now, day, time),
        Err(_) => in_zone(Local, now, day, time),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn at(s: &str, reset: &str, day: u32) -> Period {
        period(s.parse().unwrap(), day, reset, "America/New_York")
    }
    #[test]
    fn monthly_rollover_uses_merchant_zone_and_exact_instant_even_during_dst() {
        let before = at("2026-03-08T06:59:59Z", "02:30:00", 8);
        assert_eq!(before.date.to_string(), "2026-02-08");
        let after = at("2026-03-08T07:00:00Z", "02:30:00", 8);
        assert_eq!(after.date.to_string(), "2026-03-08");
        assert_eq!(after.start.with_timezone(&Utc).to_rfc3339(), "2026-03-08T07:00:00+00:00");
        for instant in ["2026-11-01T05:30:12Z", "2026-11-01T06:00:00Z"] {
            assert_eq!(at(instant, "01:30:12", 1).date.to_string(), "2026-11-01");
        }
        assert_eq!(at("2026-11-01T05:30:11Z", "01:30:12", 1).date.to_string(), "2026-10-01");
        assert!(validate(Some("../../zoneinfo"), Some("24:00:00"), Some(12)).is_some());
        assert!(validate(None, Some("23:59:60"), None).is_some());
    }
}
