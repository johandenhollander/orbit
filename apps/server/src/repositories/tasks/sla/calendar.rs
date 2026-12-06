//! Business hours for SLA timers (docs/specs/2026-12-05-sla-timers.md, "Business hours").
//!
//! A [`Calendar`] is a project's open time: weekly intervals in an IANA time zone, minus whole
//! closed days. A [`Clock`] does the timer arithmetic in milliseconds: [`Clock::Wall`] counts
//! every millisecond (24/7) and is the identity, [`Clock::Business`] counts only open time. One
//! code path thus serves both kinds of timers.
//!
//! Each walk goes day by day through local dates and stops after [`MAX_WALK_DAYS`]; a duration
//! that the calendar cannot cover within that horizon ends past it. Local times that a DST change
//! skips move forward (jiff's "compatible" rule), so an interval in the skipped hour shrinks.
//! A local time that a DST change repeats (the fall-back hour) takes its first occurrence, the
//! earlier instant (the same rule): an interval that starts or ends in that hour counts from or
//! up to the first pass through it, so an interval ending at 02:30 on such a night is an hour
//! shorter than its wall length after the change would suggest.
//!
//! The open intervals of each local date are converted once and kept in a small cache on the
//! calendar (bounded; cleared when full), so repeated walks over the same days, such as a
//! status-wide resume of many timers, do not repeat the time-zone conversions.

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

/// Days one walk looks at: twenty years.
pub const MAX_WALK_DAYS: usize = 20 * 366;
/// Open intervals on one weekday.
pub const MAX_INTERVALS_PER_DAY: usize = 4;
/// Closed days in one calendar.
pub const MAX_HOLIDAYS: usize = 400;
/// Minutes in a day: an interval may end at `24:00`.
const DAY_MINUTES: u16 = 24 * 60;

/// Dates whose intervals one calendar keeps; the cache is cleared when it is full.
const MAX_CACHED_DAYS: usize = 4_096;

/// The open intervals of one local date, as epoch milliseconds, in order (no allocation).
#[derive(Clone, Copy, Debug, Default)]
struct Day {
    intervals: [(i64, i64); MAX_INTERVALS_PER_DAY],
    len: usize,
}

impl Day {
    fn as_slice(&self) -> &[(i64, i64)] {
        &self.intervals[..self.len]
    }
}

/// A project's business hours.
#[derive(Debug)]
pub struct Calendar {
    tz: TimeZone,
    /// Index 0 is Monday. Sorted, disjoint `[start, end)` minutes of the local day.
    days: [Vec<(u16, u16)>; 7],
    holidays: BTreeSet<Date>,
    /// Converted days ([`Calendar::intervals`]).
    cache: Mutex<HashMap<Date, Day>>,
}

impl Clone for Calendar {
    fn clone(&self) -> Self {
        Self {
            tz: self.tz.clone(),
            days: self.days.clone(),
            holidays: self.holidays.clone(),
            cache: Mutex::default(),
        }
    }
}

/// Why a calendar is refused; the name of the bad part.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CalendarError {
    Timezone,
    Schedule,
    Holidays,
}

impl Calendar {
    /// A calendar from a time-zone name, `(ISO weekday 1..=7, start, end)` intervals as `HH:MM`
    /// (end may be `24:00`; start before end; no overlap on a day) and `YYYY-MM-DD` closed days.
    pub fn new(
        timezone: &str,
        schedule: &[(u8, &str, &str)],
        holidays: &[&str],
    ) -> Result<Self, CalendarError> {
        if timezone.is_empty() || timezone.len() > 64 {
            return Err(CalendarError::Timezone);
        }
        let tz = TimeZone::get(timezone).map_err(|_| CalendarError::Timezone)?;
        let mut days: [Vec<(u16, u16)>; 7] = Default::default();
        for &(day, start, end) in schedule {
            if !(1..=7).contains(&day) {
                return Err(CalendarError::Schedule);
            }
            let start = parse_minute(start, false).ok_or(CalendarError::Schedule)?;
            let end = parse_minute(end, true).ok_or(CalendarError::Schedule)?;
            if start >= end {
                return Err(CalendarError::Schedule);
            }
            days[usize::from(day - 1)].push((start, end));
        }
        if days.iter().all(Vec::is_empty) {
            return Err(CalendarError::Schedule);
        }
        for intervals in &mut days {
            if intervals.len() > MAX_INTERVALS_PER_DAY {
                return Err(CalendarError::Schedule);
            }
            intervals.sort_unstable();
            if intervals.windows(2).any(|pair| pair[1].0 < pair[0].1) {
                return Err(CalendarError::Schedule);
            }
        }
        if holidays.len() > MAX_HOLIDAYS {
            return Err(CalendarError::Holidays);
        }
        let holidays = holidays
            .iter()
            .map(|text| parse_date(text).ok_or(CalendarError::Holidays))
            .collect::<Result<BTreeSet<_>, _>>()?;
        Ok(Self {
            tz,
            days,
            holidays,
            cache: Mutex::default(),
        })
    }

    /// The open intervals of a local date, as epoch milliseconds, in order; cached.
    fn intervals(&self, date: Date) -> Day {
        if let Ok(cache) = self.cache.lock()
            && let Some(day) = cache.get(&date)
        {
            return *day;
        }
        let day = self.convert(date);
        if let Ok(mut cache) = self.cache.lock() {
            if cache.len() >= MAX_CACHED_DAYS {
                cache.clear();
            }
            cache.insert(date, day);
        }
        day
    }

    fn convert(&self, date: Date) -> Day {
        let mut day = Day::default();
        if self.holidays.contains(&date) {
            return day;
        }
        let weekday = usize::from(date.weekday().to_monday_one_offset().unsigned_abs() - 1);
        for &(start, end) in &self.days[weekday] {
            let (Some(start), Some(end)) = (self.instant(date, start), self.instant(date, end))
            else {
                continue;
            };
            if end > start && day.len < MAX_INTERVALS_PER_DAY {
                day.intervals[day.len] = (start, end);
                day.len += 1;
            }
        }
        day
    }

    /// The moment a local date's minute begins; minute 1440 is the next day's midnight.
    fn instant(&self, date: Date, minute: u16) -> Option<i64> {
        let (date, minute) = if minute >= DAY_MINUTES {
            (date.tomorrow().ok()?, 0)
        } else {
            (date, minute)
        };
        let hour = i8::try_from(minute / 60).ok()?;
        let minute = i8::try_from(minute % 60).ok()?;
        let datetime = date.at(hour, minute, 0, 0);
        Some(self.tz.to_timestamp(datetime).ok()?.as_millisecond())
    }

    fn local_date(&self, millis: i64) -> Option<Date> {
        let timestamp = Timestamp::from_millisecond(millis).ok()?;
        Some(self.tz.to_datetime(timestamp).date())
    }

    /// `start` plus `duration` of open time. A start outside the open hours waits for the next
    /// opening; a duration that ends exactly at a closing returns the closing.
    fn add(&self, start: i64, duration: i64) -> i64 {
        if duration <= 0 {
            return start;
        }
        let Some(mut date) = self.local_date(start) else {
            return start.saturating_add(duration);
        };
        let mut remaining = duration;
        let mut reached = start;
        for _ in 0..MAX_WALK_DAYS {
            for &(open, close) in self.intervals(date).as_slice() {
                if close <= start {
                    continue;
                }
                let from = open.max(start);
                let available = close - from;
                if remaining <= available {
                    return from + remaining;
                }
                remaining -= available;
                reached = close;
            }
            match date.tomorrow() {
                Ok(next) => date = next,
                Err(_) => break,
            }
        }
        reached.max(start).saturating_add(remaining)
    }

    /// The moment `duration` of open time before `due`. Without enough open time before, it
    /// lies before the earliest walked day.
    fn sub(&self, due: i64, duration: i64) -> i64 {
        if duration <= 0 {
            return due;
        }
        let Some(mut date) = self.local_date(due) else {
            return due.saturating_sub(duration);
        };
        let mut remaining = duration;
        let mut reached = due;
        for _ in 0..MAX_WALK_DAYS {
            for &(open, close) in self.intervals(date).as_slice().iter().rev() {
                if open >= due {
                    continue;
                }
                let to = close.min(due);
                let available = to - open;
                if remaining <= available {
                    return to - remaining;
                }
                remaining -= available;
                reached = open;
            }
            match date.yesterday() {
                Ok(previous) => date = previous,
                Err(_) => break,
            }
        }
        reached.min(due).saturating_sub(remaining)
    }

    /// The open time in `[from, to)`; zero when `to <= from`.
    fn between(&self, from: i64, to: i64) -> i64 {
        if to <= from {
            return 0;
        }
        let (Some(mut date), Some(last)) = (self.local_date(from), self.local_date(to)) else {
            return to - from;
        };
        let mut total = 0;
        for _ in 0..MAX_WALK_DAYS {
            if date > last {
                break;
            }
            for &(open, close) in self.intervals(date).as_slice() {
                let overlap = close.min(to) - open.max(from);
                if overlap > 0 {
                    total += overlap;
                }
            }
            match date.tomorrow() {
                Ok(next) => date = next,
                Err(_) => break,
            }
        }
        total
    }
}

/// How a timer counts time.
#[derive(Clone, Copy, Debug)]
pub enum Clock<'a> {
    /// Every millisecond counts (24/7).
    Wall,
    /// Only the calendar's open time counts.
    Business(&'a Calendar),
}

impl<'a> Clock<'a> {
    /// The clock of a timer: business hours when the timer counts them and the project has a
    /// calendar, else wall-clock time.
    #[must_use]
    pub fn of(business_hours: bool, calendar: Option<&'a Calendar>) -> Self {
        match calendar {
            Some(calendar) if business_hours => Self::Business(calendar),
            _ => Self::Wall,
        }
    }

    /// `start` plus `duration` milliseconds of this clock's time.
    #[must_use]
    pub fn add(self, start: i64, duration: i64) -> i64 {
        match self {
            Self::Wall => start.saturating_add(duration),
            Self::Business(calendar) => calendar.add(start, duration),
        }
    }

    /// The moment `duration` milliseconds of this clock's time before `due`.
    #[must_use]
    pub fn sub(self, due: i64, duration: i64) -> i64 {
        match self {
            Self::Wall => due.saturating_sub(duration),
            Self::Business(calendar) => calendar.sub(due, duration),
        }
    }

    /// This clock's time in `[from, to)`, in milliseconds; zero when `to <= from`.
    #[must_use]
    pub fn between(self, from: i64, to: i64) -> i64 {
        match self {
            Self::Wall => to.saturating_sub(from).max(0),
            Self::Business(calendar) => calendar.between(from, to),
        }
    }
}

/// `HH:MM` as minutes of the day; `24:00` only as an end.
fn parse_minute(text: &str, end: bool) -> Option<u16> {
    let (hours, minutes) = text.split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let hours: u16 = hours.parse().ok()?;
    let minutes: u16 = minutes.parse().ok()?;
    if minutes > 59 {
        return None;
    }
    match hours {
        0..=23 => Some(hours * 60 + minutes),
        24 if end && minutes == 0 => Some(DAY_MINUTES),
        _ => None,
    }
}

/// A `YYYY-MM-DD` date between 1970 and 2200.
fn parse_date(text: &str) -> Option<Date> {
    if text.len() != 10 {
        return None;
    }
    let date: Date = text.parse().ok()?;
    (1970..=2200).contains(&date.year()).then_some(date)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;

    fn at(text: &str) -> i64 {
        // A local time in Europe/Amsterdam.
        let datetime: jiff::civil::DateTime = text.parse().unwrap();
        TimeZone::get("Europe/Amsterdam")
            .unwrap()
            .to_timestamp(datetime)
            .unwrap()
            .as_millisecond()
    }

    fn office(holidays: &[&str]) -> Calendar {
        let schedule: Vec<(u8, &str, &str)> = (1..=5).map(|day| (day, "09:00", "17:00")).collect();
        Calendar::new("Europe/Amsterdam", &schedule, holidays).unwrap()
    }

    #[test]
    fn the_wall_clock_is_the_identity() {
        let clock = Clock::Wall;
        assert_eq!(clock.add(1_000, 500), 1_500);
        assert_eq!(clock.sub(1_000, 500), 500);
        assert_eq!(clock.between(1_000, 1_500), 500);
        assert_eq!(clock.between(1_500, 1_000), 0);
        assert!(matches!(Clock::of(false, Some(&office(&[]))), Clock::Wall));
        assert!(matches!(Clock::of(true, None), Clock::Wall));
    }

    #[test]
    fn add_counts_open_hours_only() {
        let calendar = office(&[]);
        let clock = Clock::Business(&calendar);
        // 2026-12-07 is a Monday.
        assert_eq!(
            clock.add(at("2026-12-07T10:00"), 2 * HOUR),
            at("2026-12-07T12:00")
        );
        // Ends at the closing exactly.
        assert_eq!(
            clock.add(at("2026-12-07T10:00"), 7 * HOUR),
            at("2026-12-07T17:00")
        );
        // Carries over to the next morning.
        assert_eq!(
            clock.add(at("2026-12-07T16:00"), 2 * HOUR),
            at("2026-12-08T10:00")
        );
        // A start outside the hours waits for the next opening.
        assert_eq!(
            clock.add(at("2026-12-07T06:30"), 30 * MIN),
            at("2026-12-07T09:30")
        );
        assert_eq!(
            clock.add(at("2026-12-07T20:00"), 30 * MIN),
            at("2026-12-08T09:30")
        );
        // Friday evening to Monday: the weekend is closed.
        assert_eq!(
            clock.add(at("2026-12-11T16:30"), HOUR),
            at("2026-12-14T09:30")
        );
        assert_eq!(
            clock.add(at("2026-12-12T11:00"), 4 * HOUR),
            at("2026-12-14T13:00")
        );
        // A week of open time is five days.
        assert_eq!(
            clock.add(at("2026-12-07T09:00"), 40 * HOUR),
            at("2026-12-11T17:00")
        );
        assert_eq!(clock.add(at("2026-12-07T10:00"), 0), at("2026-12-07T10:00"));
    }

    #[test]
    fn holidays_are_closed_all_day() {
        let calendar = office(&["2026-12-25", "2026-12-28"]);
        let clock = Clock::Business(&calendar);
        // Thursday 24th 16:00 + 2h: Friday 25th and the weekend and Monday 28th are closed.
        assert_eq!(
            clock.add(at("2026-12-24T16:00"), 2 * HOUR),
            at("2026-12-29T10:00")
        );
        assert_eq!(
            clock.between(at("2026-12-24T16:00"), at("2026-12-29T10:00")),
            2 * HOUR
        );
        assert_eq!(
            clock.sub(at("2026-12-29T10:00"), 2 * HOUR),
            at("2026-12-24T16:00")
        );
    }

    #[test]
    fn several_intervals_a_day() {
        let schedule = [
            (1, "08:00", "12:00"),
            (1, "13:00", "17:00"),
            (2, "13:00", "14:00"),
            (2, "08:00", "09:00"),
        ];
        let calendar = Calendar::new("Europe/Amsterdam", &schedule, &[]).unwrap();
        let clock = Clock::Business(&calendar);
        // Monday 11:00 + 2h: one hour before lunch, one after.
        assert_eq!(
            clock.add(at("2026-12-07T11:00"), 2 * HOUR),
            at("2026-12-07T14:00")
        );
        // Lunch counts nothing.
        assert_eq!(
            clock.between(at("2026-12-07T12:00"), at("2026-12-07T13:00")),
            0
        );
        // Monday 16:30 + 1h: half an hour Monday, then Tuesday 08:00-08:30.
        assert_eq!(
            clock.add(at("2026-12-07T16:30"), HOUR),
            at("2026-12-08T08:30")
        );
        // Tuesday 08:30 + 1h: 30 minutes, then the 13:00 interval.
        assert_eq!(
            clock.add(at("2026-12-08T08:30"), HOUR),
            at("2026-12-08T13:30")
        );
        // Tuesday 14:00 + 1h: next Monday 09:00.
        assert_eq!(
            clock.add(at("2026-12-08T14:00"), HOUR),
            at("2026-12-14T09:00")
        );
        assert_eq!(
            clock.sub(at("2026-12-07T14:00"), 2 * HOUR),
            at("2026-12-07T11:00")
        );
    }

    #[test]
    fn dst_changes_keep_local_opening_times() {
        // Every day 00:00-24:00 counts the real length of the day.
        let schedule: Vec<(u8, &str, &str)> = (1..=7).map(|day| (day, "00:00", "24:00")).collect();
        let calendar = Calendar::new("Europe/Amsterdam", &schedule, &[]).unwrap();
        let clock = Clock::Business(&calendar);
        // 2027-03-28: clocks go forward, the day has 23 hours.
        assert_eq!(
            clock.between(at("2027-03-28T00:00"), at("2027-03-29T00:00")),
            23 * HOUR
        );
        // 2026-10-25: clocks go back, the day has 25 hours.
        assert_eq!(
            clock.between(at("2026-10-25T00:00"), at("2026-10-26T00:00")),
            25 * HOUR
        );
        // An office day keeps 09:00 local time across the change.
        let calendar = office(&[]);
        let clock = Clock::Business(&calendar);
        // Friday 2027-03-26 16:00 + 2h: Monday 2027-03-29 10:00 local (CEST now).
        let due = clock.add(at("2027-03-26T16:00"), 2 * HOUR);
        assert_eq!(due, at("2027-03-29T10:00"));
        assert_eq!(
            due - at("2027-03-26T16:00"),
            2 * 24 * HOUR + 18 * HOUR - HOUR
        );
        assert_eq!(clock.sub(due, 2 * HOUR), at("2027-03-26T16:00"));
        // October: Friday 2026-10-23 16:00 + 2h is Monday 10:00 (CET).
        assert_eq!(
            clock.add(at("2026-10-23T16:00"), 2 * HOUR),
            at("2026-10-26T10:00")
        );
        // An interval in the skipped hour shrinks to nothing.
        let calendar = Calendar::new(
            "Europe/Amsterdam",
            &[(7, "02:00", "03:00"), (1, "09:00", "10:00")],
            &[],
        )
        .unwrap();
        assert_eq!(
            Clock::Business(&calendar).between(at("2027-03-27T00:00"), at("2027-03-29T00:00")),
            0
        );
    }

    #[test]
    fn add_sub_and_between_agree() {
        let calendar = office(&["2026-12-25"]);
        let clock = Clock::Business(&calendar);
        let start = at("2026-12-07T10:17");
        for minutes in [1, 59, 60, 61, 479, 480, 481, 2_400, 10_000] {
            let duration = minutes * MIN;
            let end = clock.add(start, duration);
            assert_eq!(clock.between(start, end), duration, "{minutes}");
            assert_eq!(clock.sub(end, duration), start, "{minutes}");
            // Composition: two adds are one add.
            assert_eq!(
                clock.add(clock.add(start, duration), 7 * MIN),
                clock.add(start, duration + 7 * MIN)
            );
        }
    }

    #[test]
    fn sub_before_a_closed_stretch() {
        let calendar = office(&[]);
        let clock = Clock::Business(&calendar);
        // 80 % point of a 10-hour target due Tuesday 11:00: 2 hours before, Monday 17:00.
        assert_eq!(
            clock.sub(at("2026-12-08T11:00"), 2 * HOUR),
            at("2026-12-08T09:00")
        );
        assert_eq!(
            clock.sub(at("2026-12-08T10:00"), 2 * HOUR),
            at("2026-12-07T16:00")
        );
        // Due on Monday 09:30: 1 hour before is Friday 16:30.
        assert_eq!(
            clock.sub(at("2026-12-14T09:30"), HOUR),
            at("2026-12-11T16:30")
        );
    }

    #[test]
    fn walks_are_bounded() {
        // One minute a week: a year of open time is beyond the horizon, and still returns.
        let calendar = Calendar::new("UTC", &[(3, "12:00", "12:01")], &[]).unwrap();
        let clock = Clock::Business(&calendar);
        let start = at("2026-12-07T00:00");
        let far = clock.add(start, 366 * 24 * HOUR);
        assert!(far > start + 20 * 365 * 24 * HOUR);
        assert!(clock.sub(start, 366 * 24 * HOUR) < start);
        // Out-of-range instants fall back to wall-clock arithmetic.
        assert_eq!(clock.add(i64::MAX - 10, 5), i64::MAX - 5);
    }

    #[test]
    fn calendars_are_checked() {
        let ok = [(1, "09:00", "17:00")];
        assert_eq!(
            Calendar::new("Mars/Base", &ok, &[]).unwrap_err(),
            CalendarError::Timezone
        );
        assert!(Calendar::new("UTC", &ok, &[]).is_ok());
        assert!(Calendar::new("Asia/Tokyo", &[(7, "00:00", "24:00")], &[]).is_ok());
        for bad in [
            vec![],
            vec![(0, "09:00", "17:00")],
            vec![(8, "09:00", "17:00")],
            vec![(1, "17:00", "09:00")],
            vec![(1, "09:00", "09:00")],
            vec![(1, "9:00", "17:00")],
            vec![(1, "09:00", "24:01")],
            vec![(1, "24:00", "24:00")],
            vec![(1, "09:60", "10:00")],
            vec![(1, "09:00", "12:00"), (1, "11:00", "13:00")],
            vec![
                (1, "01:00", "02:00"),
                (1, "03:00", "04:00"),
                (1, "05:00", "06:00"),
                (1, "07:00", "08:00"),
                (1, "09:00", "10:00"),
            ],
        ] {
            assert_eq!(
                Calendar::new("UTC", &bad, &[]).unwrap_err(),
                CalendarError::Schedule,
                "{bad:?}"
            );
        }
        // Touching intervals are fine.
        assert!(Calendar::new("UTC", &[(1, "09:00", "12:00"), (1, "12:00", "13:00")], &[]).is_ok());
        for bad in [
            "2026-13-01",
            "26-12-25",
            "2026-02-30",
            "1900-01-01",
            "2026-12-25T00:00",
        ] {
            assert_eq!(
                Calendar::new("UTC", &ok, &[bad]).unwrap_err(),
                CalendarError::Holidays,
                "{bad}"
            );
        }
        let many: Vec<String> = (0..401)
            .map(|day| {
                Date::new(2027, 1, 1)
                    .unwrap()
                    .checked_add(jiff::Span::new().days(day))
                    .unwrap()
                    .to_string()
            })
            .collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(
            Calendar::new("UTC", &ok, &many).unwrap_err(),
            CalendarError::Holidays
        );
        assert!(Calendar::new("UTC", &ok, &many[..400]).is_ok());
    }
}
