use chrono::{
    DateTime, Datelike, Local, Months, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone,
    Timelike, Weekday,
};
use std::sync::OnceLock;

/// The day Calix was asked to open on, from its command line.
///
/// One optional positional `YYYY-MM-DD`; anything starting with `-` belongs to
/// GTK and is left alone. A date that doesn't parse is an error rather than a
/// silent fall back to today — being shown the wrong day is worse than being
/// told the day was unreadable.
pub fn parse_date_arg(args: &[String]) -> Result<Option<NaiveDate>, String> {
    let Some(arg) = args.iter().skip(1).find(|arg| !arg.starts_with('-')) else {
        return Ok(None);
    };
    NaiveDate::parse_from_str(arg, "%Y-%m-%d")
        .map(Some)
        .map_err(|_| format!("not a date: {arg} (expected YYYY-MM-DD)"))
}

/// First day of the week: Sunday until startup sets the locale's.
static FIRST_WEEKDAY: OnceLock<Weekday> = OnceLock::new();

/// Sets the first day of the week. Only the first call counts.
pub fn set_first_weekday(day: Weekday) {
    let _ = FIRST_WEEKDAY.set(day);
}

/// The first day of the week.
pub fn first_weekday() -> Weekday {
    FIRST_WEEKDAY.get().copied().unwrap_or(Weekday::Sun)
}

/// The start of the week containing `date`.
pub fn week_start(date: NaiveDate) -> NaiveDate {
    week_start_on(date, first_weekday())
}

/// The start of the week containing `date`, for weeks beginning on `first`.
fn week_start_on(date: NaiveDate, first: Weekday) -> NaiveDate {
    let days_since_start = date.weekday().days_since(first);
    date - chrono::Duration::days(days_since_start as i64)
}

/// The seven weekdays, beginning on `first`.
pub fn weekdays_from(first: Weekday) -> [Weekday; 7] {
    let mut days = [first; 7];
    for i in 1..7 {
        days[i] = days[i - 1].succ();
    }
    days
}

/// Decodes glibc's `_NL_TIME_WEEK_1STDAY` (19971130 = Sunday, 19971201 =
/// Monday) and 1-based `_NL_TIME_FIRST_WEEKDAY`, as GtkCalendar does.
pub fn first_weekday_from_langinfo(week_1stday: u32, first_weekday: u8) -> Option<Weekday> {
    let origin = match week_1stday {
        19971130 => Weekday::Sun,
        19971201 => Weekday::Mon,
        _ => return None,
    };
    let offset = usize::from(first_weekday.checked_sub(1)?);
    weekdays_from(origin).get(offset).copied()
}

/// Whether a locale writes "October 11" or "11 October".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateOrder {
    MonthFirst,
    DayFirst,
}

/// Whether a locale writes "2:30 PM" or "14:30".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    TwelveHour,
    TwentyFourHour,
}

/// One calendar day with its names already taken from the locale.
#[derive(Clone)]
pub struct NamedDate {
    pub weekday: String,
    pub weekday_abbrev: String,
    pub month: String,
    pub month_abbrev: String,
    pub month_number: u32,
    pub day: u32,
    pub year: i32,
}

/// Reads a POSIX `d_fmt` string. Day before month means the day is written
/// first; anything else keeps the month-first order.
pub fn date_order(format: &str) -> DateOrder {
    let bytes = format.as_bytes();
    let mut index = 0;
    let mut day_at = None;
    let mut month_at = None;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            index += 1;
            continue;
        }
        index += 1;
        if index >= bytes.len() {
            break;
        }
        if bytes[index] == b'%' {
            index += 1;
            continue;
        }
        while index < bytes.len() && matches!(bytes[index], b'-' | b'_' | b'0' | b'^' | b'#' | b' ')
        {
            index += 1;
        }
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index < bytes.len() && matches!(bytes[index], b'E' | b'O') {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        match bytes[index] {
            b'd' | b'e' => {
                day_at.get_or_insert(index);
            }
            b'm' | b'b' | b'B' | b'h' => {
                month_at.get_or_insert(index);
            }
            _ => {}
        }
        index += 1;
    }
    match (day_at, month_at) {
        (Some(day), Some(month)) if day < month => DateOrder::DayFirst,
        _ => DateOrder::MonthFirst,
    }
}

/// Reads a POSIX `t_fmt`. A 12-hour marker wins; a 24-hour marker otherwise
/// selects that clock. An empty or unrecognized format stays 12-hour, which
/// is what the grids showed before a locale was read.
pub fn clock_from_format(format: &str) -> Clock {
    let bytes = format.as_bytes();
    let mut index = 0;
    let mut saw_24 = false;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            index += 1;
            continue;
        }
        index += 1;
        if index >= bytes.len() {
            break;
        }
        if bytes[index] == b'%' {
            index += 1;
            continue;
        }
        while index < bytes.len() && matches!(bytes[index], b'-' | b'_' | b'0' | b'^' | b'#' | b' ')
        {
            index += 1;
        }
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index < bytes.len() && matches!(bytes[index], b'E' | b'O') {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        match bytes[index] {
            b'I' | b'l' | b'p' | b'P' | b'r' => return Clock::TwelveHour,
            b'H' | b'k' | b'R' | b'T' => saw_24 = true,
            _ => {}
        }
        index += 1;
    }
    if saw_24 {
        Clock::TwentyFourHour
    } else {
        Clock::TwelveHour
    }
}

/// "9:05 AM" or "9:05". No leading zero on the hour, and no seconds.
pub fn format_time(time: NaiveTime, clock: Clock) -> String {
    let minute = time.minute();
    match clock {
        Clock::TwelveHour => {
            let hour = time.hour();
            let (display, suffix) = match hour {
                0 => (12, "AM"),
                1..=11 => (hour, "AM"),
                12 => (12, "PM"),
                _ => (hour - 12, "PM"),
            };
            format!("{display}:{minute:02} {suffix}")
        }
        Clock::TwentyFourHour => format!("{}:{minute:02}", time.hour()),
    }
}

/// The week-grid label for one hour: "1 PM" or "13:00".
pub fn hour_label(hour: u32, clock: Clock) -> String {
    let hour = hour % 24;
    match clock {
        Clock::TwelveHour => match hour {
            0 => "12 AM".to_string(),
            1..=11 => format!("{hour} AM"),
            12 => "12 PM".to_string(),
            _ => format!("{} PM", hour - 12),
        },
        Clock::TwentyFourHour => format!("{hour}:00"),
    }
}

/// "Sunday, October 11, 2026", or the day-first form of the same date.
pub fn long_date(date: &NamedDate, order: DateOrder) -> String {
    match order {
        DateOrder::MonthFirst => format!(
            "{}, {} {}, {}",
            date.weekday, date.month, date.day, date.year
        ),
        DateOrder::DayFirst => format!(
            "{}, {} {} {}",
            date.weekday, date.day, date.month, date.year
        ),
    }
}

/// "Thursday, July 23", without the year. Used where the year is obvious.
pub fn weekday_and_date(date: &NamedDate, order: DateOrder) -> String {
    match order {
        DateOrder::MonthFirst => format!("{}, {} {}", date.weekday, date.month, date.day),
        DateOrder::DayFirst => format!("{}, {} {}", date.weekday, date.day, date.month),
    }
}

/// "Mon, Aug 10, 2026" or "Mon, Aug 10".
pub fn short_date(date: &NamedDate, order: DateOrder, include_year: bool) -> String {
    match (order, include_year) {
        (DateOrder::MonthFirst, true) => format!(
            "{}, {} {}, {}",
            date.weekday_abbrev, date.month_abbrev, date.day, date.year
        ),
        (DateOrder::MonthFirst, false) => format!(
            "{}, {} {}",
            date.weekday_abbrev, date.month_abbrev, date.day
        ),
        (DateOrder::DayFirst, true) => format!(
            "{}, {} {} {}",
            date.weekday_abbrev, date.day, date.month_abbrev, date.year
        ),
        (DateOrder::DayFirst, false) => {
            format!(
                "{}, {} {}",
                date.weekday_abbrev, date.day, date.month_abbrev
            )
        }
    }
}

/// "Oct 26, 4:07 PM". The clock text is already formatted. The day and the
/// month abbreviation trade places when the locale writes the day first.
pub fn updated_stamp(month_abbrev: &str, day: u32, order: DateOrder, time: &str) -> String {
    match order {
        DateOrder::MonthFirst => format!("{month_abbrev} {day}, {time}"),
        DateOrder::DayFirst => format!("{day} {month_abbrev}, {time}"),
    }
}

/// The header for a week, compact when both days share a month.
pub fn week_range(start: &NamedDate, end: &NamedDate, order: DateOrder) -> String {
    let same_month = start.month_number == end.month_number && start.year == end.year;
    match (order, same_month) {
        (DateOrder::MonthFirst, true) => format!(
            "{} {} – {}, {}",
            start.month_abbrev, start.day, end.day, end.year
        ),
        (DateOrder::MonthFirst, false) => format!(
            "{} {} – {} {}, {}",
            start.month_abbrev, start.day, end.month_abbrev, end.day, end.year
        ),
        (DateOrder::DayFirst, true) => format!(
            "{} – {} {} {}",
            start.day, end.day, start.month_abbrev, end.year
        ),
        (DateOrder::DayFirst, false) => format!(
            "{} {} – {} {} {}",
            start.day, start.month_abbrev, end.day, end.month_abbrev, end.year
        ),
    }
}

/// The 7 dates of the week containing `date`.
pub fn week_dates(date: NaiveDate) -> [NaiveDate; 7] {
    let start = week_start(date);
    std::array::from_fn(|i| start + chrono::Duration::days(i as i64))
}

/// The first day of the month containing `date`.
pub fn month_start(date: NaiveDate) -> NaiveDate {
    date.with_day(1).expect("day 1 is always valid")
}

/// 42 dates (6 full weeks) covering the month containing `date`, including
/// leading/trailing days from adjacent months.
pub fn month_grid(date: NaiveDate) -> [NaiveDate; 42] {
    let grid_start = week_start(month_start(date));
    std::array::from_fn(|i| grid_start + chrono::Duration::days(i as i64))
}

/// Half-open [start, end) date range covering everything `month_grid` shows.
pub fn month_grid_bounds(date: NaiveDate) -> (NaiveDate, NaiveDate) {
    let grid = month_grid(date);
    (grid[0], grid[41] + chrono::Duration::days(1))
}

/// Half-open [start, end) date range covering the week containing `date`.
pub fn week_bounds(date: NaiveDate) -> (NaiveDate, NaiveDate) {
    let start = week_start(date);
    (start, start + chrono::Duration::days(7))
}

/// Half-open [start, end) date range covering a single day.
pub fn day_bounds(date: NaiveDate) -> (NaiveDate, NaiveDate) {
    (date, date + chrono::Duration::days(1))
}

/// January 1st of the year containing `date`.
pub fn year_start(date: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), 1, 1).expect("January 1st is always valid")
}

/// Half-open [start, end) date range covering the whole year containing
/// `date`.
pub fn year_bounds(date: NaiveDate) -> (NaiveDate, NaiveDate) {
    let start = year_start(date);
    (
        start,
        NaiveDate::from_ymd_opt(date.year() + 1, 1, 1).expect("January 1st is always valid"),
    )
}

/// The twelve month anchors of the year containing `date`, January first.
pub fn year_months(date: NaiveDate) -> [NaiveDate; 12] {
    let year = date.year();
    std::array::from_fn(|i| {
        NaiveDate::from_ymd_opt(year, i as u32 + 1, 1).expect("months 1..=12 are always valid")
    })
}

/// Shift `date` forward/backward by whole years.
///
/// Goes through `shift_months` so February 29th lands on the 28th of a common
/// year rather than failing, the same clamping every other shift uses.
pub fn shift_years(date: NaiveDate, delta: i32) -> NaiveDate {
    shift_months(date, delta * 12)
}

/// Shift `date` forward (delta > 0) or backward (delta < 0) by whole months,
/// clamping the day-of-month if the target month is shorter.
pub fn shift_months(date: NaiveDate, delta: i32) -> NaiveDate {
    if delta >= 0 {
        date.checked_add_months(Months::new(delta as u32))
    } else {
        date.checked_sub_months(Months::new((-delta) as u32))
    }
    .expect("date arithmetic stays within chrono's supported range")
}

/// Shift `date` forward/backward by whole weeks.
pub fn shift_weeks(date: NaiveDate, delta: i32) -> NaiveDate {
    date + chrono::Duration::weeks(delta as i64)
}

/// Shift `date` forward/backward by whole days.
pub fn shift_days(date: NaiveDate, delta: i32) -> NaiveDate {
    date + chrono::Duration::days(delta as i64)
}

/// The first instant of the calendar day `date` in timezone `tz`.
///
/// Almost every day starts at 00:00, but real timezone histories include days
/// whose midnight was skipped or repeated by a DST/offset transition — for
/// example São Paulo sprang forward at 00:00 on 2017-10-15 (so that day has no
/// midnight), and Pacific/Apia skipped all of 2011-12-30 for the date-line
/// change. Rather than panic (as `.single().expect(...)` would) or silently
/// drop the day (as `.single()?` would), resolve to the first wall-clock
/// instant the civil day actually reached.
pub fn day_start_in<Tz: TimeZone>(tz: &Tz, date: NaiveDate) -> DateTime<Tz> {
    resolve_forward(tz, date.and_time(NaiveTime::MIN))
}

/// The instant a wall-clock reading names in `tz`, resolved forward when the
/// clock makes that ambiguous or impossible.
///
/// A reading inside a repeated hour (the clocks fell back) takes its first
/// occurrence. A reading the clocks skipped over (they sprang forward) is read
/// with the offset that was in force just before the gap, as RFC 5545 §3.3.5
/// prescribes: 2:30 AM in a 2–3 AM gap is the instant that shows as 3:30 AM
/// once the clocks have moved, which is what Apple and Google display for it.
/// Only a zone that skips more than two whole days would leave no offset to
/// find, and then the reading is taken as UTC rather than panicking.
pub fn resolve_forward<Tz: TimeZone>(tz: &Tz, naive: NaiveDateTime) -> DateTime<Tz> {
    if let Some(instant) = tz.from_local_datetime(&naive).earliest() {
        return instant;
    }
    // The offset before the gap is the one the last real minute before it had.
    let before_gap = (1..=48 * 60).find_map(|minutes| {
        tz.from_local_datetime(&(naive - chrono::Duration::minutes(minutes)))
            .earliest()
    });
    match before_gap {
        Some(before) => {
            let offset = chrono::Duration::seconds(before.offset().fix().local_minus_utc().into());
            tz.from_utc_datetime(&(naive - offset))
        }
        None => tz.from_utc_datetime(&naive),
    }
}

/// [`day_start_in`] specialized to the system's local timezone — turning a
/// `NaiveDate` (as the calendar grids use) into the local `DateTime` that the
/// storage and sync layers work in.
pub fn local_day_start(date: NaiveDate) -> DateTime<Local> {
    day_start_in(&Local, date)
}

/// The last calendar day an event's `[start, end)` span covers.
///
/// A span ending at exactly midnight ends the day before: that's the form an
/// all-day event arrives in from Google and CalDAV, both of which give the end
/// date exclusive, and it's what stops a one-day event from painting over two.
/// A zero-length span is left on its own day rather than backed off the
/// calendar entirely.
pub fn last_covered_day(start: DateTime<Local>, end: DateTime<Local>) -> NaiveDate {
    last_covered_day_in(&Local, start, end)
}

/// [`last_covered_day`] in `tz`. An end exactly at the start of its day is
/// exclusive, and that start is not always midnight: where the clocks skip
/// midnight (Santiago, 2026-09-06) the day begins at 01:00.
pub fn last_covered_day_in<Tz: TimeZone>(
    tz: &Tz,
    start: DateTime<Tz>,
    end: DateTime<Tz>,
) -> NaiveDate {
    let last = end.date_naive();
    if end > start && end == day_start_in(tz, last) {
        return last - chrono::Duration::days(1);
    }
    last
}

/// The machine's IANA time zone, when it has a name chrono-tz knows.
pub fn local_zone() -> Option<chrono_tz::Tz> {
    iana_time_zone::get_timezone().ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn year_bounds_covers_january_through_december() {
        assert_eq!(year_bounds(d(2026, 8, 10)), (d(2026, 1, 1), d(2027, 1, 1)));
        // Half-open, so the last day of the year is inside and the boundary is
        // the next January 1st.
        assert_eq!(year_bounds(d(2026, 12, 31)), (d(2026, 1, 1), d(2027, 1, 1)));
    }

    #[test]
    fn year_months_lists_the_twelve_first_of_months() {
        let months = year_months(d(2026, 8, 10));
        assert_eq!(months[0], d(2026, 1, 1));
        assert_eq!(months[11], d(2026, 12, 1));
        assert!(months.iter().all(|month| month.day() == 1));
    }

    #[test]
    fn shifting_years_clamps_a_leap_day() {
        // 2028 is a leap year, 2029 is not; the 29th has to land somewhere
        // real rather than panicking.
        assert_eq!(shift_years(d(2028, 2, 29), 1), d(2029, 2, 28));
        assert_eq!(shift_years(d(2028, 2, 29), -1), d(2027, 2, 28));
    }

    #[test]
    fn shifting_years_moves_whole_years() {
        assert_eq!(shift_years(d(2026, 8, 10), 2), d(2028, 8, 10));
        assert_eq!(shift_years(d(2026, 8, 10), -3), d(2023, 8, 10));
        assert_eq!(shift_years(d(2026, 8, 10), 0), d(2026, 8, 10));
    }

    fn at(y: i32, m: u32, day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(y, m, day, hour, minute, 0)
            .single()
            .expect("an unambiguous local time")
    }

    #[test]
    fn a_span_ending_at_midnight_covers_through_the_day_before() {
        // How an all-day event is stored: Google and CalDAV both send the end
        // date exclusive, so a single day runs midnight to midnight.
        assert_eq!(
            last_covered_day(at(2026, 8, 31, 0, 0), at(2026, 9, 1, 0, 0)),
            d(2026, 8, 31)
        );
    }

    #[test]
    fn a_span_ending_during_a_day_covers_that_day() {
        assert_eq!(
            last_covered_day(at(2026, 8, 31, 9, 0), at(2026, 8, 31, 10, 30)),
            d(2026, 8, 31)
        );
    }

    #[test]
    fn a_multi_day_all_day_span_covers_through_its_last_whole_day() {
        assert_eq!(
            last_covered_day(at(2026, 8, 31, 0, 0), at(2026, 9, 3, 0, 0)),
            d(2026, 9, 2)
        );
    }

    #[test]
    fn an_empty_span_at_midnight_stays_on_its_own_day() {
        // Backing this one off would put the event on no day at all.
        let midnight = at(2026, 8, 31, 0, 0);
        assert_eq!(last_covered_day(midnight, midnight), d(2026, 8, 31));
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn no_arguments_asks_for_no_particular_day() {
        assert_eq!(parse_date_arg(&["calix".into()]), Ok(None));
    }

    #[test]
    fn an_iso_date_argument_is_the_day_to_open_on() {
        assert_eq!(
            parse_date_arg(&["calix".into(), "2026-08-22".into()]),
            Ok(Some(d(2026, 8, 22)))
        );
    }

    #[test]
    fn flags_are_left_for_gtk_rather_than_read_as_a_date() {
        assert_eq!(
            parse_date_arg(&["calix".into(), "--gapplication-service".into()]),
            Ok(None)
        );
    }

    #[test]
    fn a_date_that_is_not_a_date_is_reported_rather_than_ignored() {
        assert!(parse_date_arg(&["calix".into(), "2026-02-30".into()]).is_err());
        assert!(parse_date_arg(&["calix".into(), "tomorrow".into()]).is_err());
    }

    #[test]
    fn week_start_lands_on_sunday() {
        // 2026-07-08 is a Wednesday.
        assert_eq!(week_start(d(2026, 7, 8)), d(2026, 7, 5));
        // Sunday itself should map to itself.
        assert_eq!(week_start(d(2026, 7, 5)), d(2026, 7, 5));
    }

    #[test]
    fn week_start_on_monday_lands_on_the_preceding_monday() {
        // 2026-07-08 is a Wednesday; a Sunday belongs to the week before it.
        assert_eq!(week_start_on(d(2026, 7, 8), Weekday::Mon), d(2026, 7, 6));
        assert_eq!(week_start_on(d(2026, 7, 5), Weekday::Mon), d(2026, 6, 29));
    }

    #[test]
    fn weekdays_from_starts_on_the_given_day_and_wraps() {
        use Weekday::*;
        assert_eq!(weekdays_from(Mon), [Mon, Tue, Wed, Thu, Fri, Sat, Sun]);
        assert_eq!(weekdays_from(Sat), [Sat, Sun, Mon, Tue, Wed, Thu, Fri]);
    }

    #[test]
    fn langinfo_first_weekday_covers_sunday_monday_and_saturday_locales() {
        // en_US / de_DE / ar_EG as glibc reports them.
        assert_eq!(first_weekday_from_langinfo(19971130, 1), Some(Weekday::Sun));
        assert_eq!(first_weekday_from_langinfo(19971130, 2), Some(Weekday::Mon));
        assert_eq!(first_weekday_from_langinfo(19971130, 7), Some(Weekday::Sat));
        // A Monday origin (19971201) shifts by one.
        assert_eq!(first_weekday_from_langinfo(19971201, 1), Some(Weekday::Mon));
    }

    #[test]
    fn langinfo_first_weekday_rejects_values_it_cannot_interpret() {
        assert_eq!(first_weekday_from_langinfo(20000101, 1), None);
        assert_eq!(first_weekday_from_langinfo(19971130, 0), None);
        assert_eq!(first_weekday_from_langinfo(19971130, 8), None);
    }

    #[test]
    fn week_dates_spans_seven_consecutive_days() {
        let dates = week_dates(d(2026, 7, 8));
        assert_eq!(dates[0], d(2026, 7, 5));
        assert_eq!(dates[6], d(2026, 7, 11));
    }

    #[test]
    fn month_grid_covers_full_month_with_padding() {
        // July 2026: 1st is a Wednesday, 31 days.
        let grid = month_grid(d(2026, 7, 15));
        assert_eq!(grid.len(), 42);
        assert_eq!(grid[0], d(2026, 6, 28)); // leading days from June
        assert!(grid.contains(&d(2026, 7, 1)));
        assert!(grid.contains(&d(2026, 7, 31)));
        assert_eq!(grid[41], d(2026, 8, 8)); // trailing days into August
    }

    #[test]
    fn shift_months_clamps_short_months() {
        // Jan 31 + 1 month -> Feb has no 31st, chrono clamps to Feb 28/29.
        assert_eq!(shift_months(d(2026, 1, 31), 1), d(2026, 2, 28));
        assert_eq!(shift_months(d(2026, 3, 1), -1), d(2026, 2, 1));
    }

    #[test]
    fn shift_weeks_moves_by_seven_days() {
        assert_eq!(shift_weeks(d(2026, 7, 8), 1), d(2026, 7, 15));
        assert_eq!(shift_weeks(d(2026, 7, 8), -1), d(2026, 7, 1));
    }

    #[test]
    fn shift_days_moves_by_one_day() {
        assert_eq!(shift_days(d(2026, 7, 8), 1), d(2026, 7, 9));
        assert_eq!(shift_days(d(2026, 7, 8), -1), d(2026, 7, 7));
    }

    #[test]
    fn day_start_is_midnight_for_an_ordinary_day() {
        let tz = chrono_tz::America::New_York;
        assert_eq!(
            day_start_in(&tz, d(2026, 3, 10)).naive_local(),
            d(2026, 3, 10).and_hms_opt(0, 0, 0).unwrap()
        );
    }

    #[test]
    fn day_start_uses_the_first_real_instant_when_midnight_is_skipped() {
        // São Paulo sprang forward at midnight on 2017-10-15 (00:00 -> 01:00),
        // so that civil day never had a 00:00. Old code panicked here.
        let tz = chrono_tz::America::Sao_Paulo;
        assert_eq!(
            day_start_in(&tz, d(2017, 10, 15)).naive_local(),
            d(2017, 10, 15).and_hms_opt(1, 0, 0).unwrap()
        );
    }

    #[test]
    fn santiago_skips_midnight_on_2026_09_06() {
        let tz = chrono_tz::America::Santiago;
        let start = day_start_in(&tz, d(2026, 9, 6));
        assert_eq!(
            start.naive_local(),
            d(2026, 9, 6).and_hms_opt(1, 0, 0).unwrap(),
            "exclusive all-day end is 01:00, which last_covered_day does not treat as exclusive"
        );
    }

    #[test]
    fn an_end_at_a_skipped_midnight_does_not_cover_that_day() {
        // Santiago's day of 2026-09-06 starts at 01:00, so that is where an
        // all-day event on the 5th ends.
        let tz = chrono_tz::America::Santiago;
        let start = day_start_in(&tz, d(2026, 9, 5));
        let end = day_start_in(&tz, d(2026, 9, 6));
        assert_eq!(last_covered_day_in(&tz, start, end), d(2026, 9, 5));
    }

    #[test]
    fn day_start_survives_a_wholly_skipped_civil_date() {
        // Pacific/Apia skipped all of 2011-12-30 for the date-line change; the
        // requirement is a real instant rather than a panic.
        let tz = chrono_tz::Pacific::Apia;
        let start = day_start_in(&tz, d(2011, 12, 30));
        assert!(start.naive_local() >= d(2011, 12, 30).and_hms_opt(0, 0, 0).unwrap());
    }

    fn october_eleventh() -> NamedDate {
        NamedDate {
            weekday: "Sunday".into(),
            weekday_abbrev: "Sun".into(),
            month: "October".into(),
            month_abbrev: "Oct".into(),
            month_number: 10,
            day: 11,
            year: 2026,
        }
    }

    #[test]
    fn an_american_date_format_writes_the_month_first() {
        assert_eq!(date_order("%m/%d/%Y"), DateOrder::MonthFirst);
        assert_eq!(date_order("%m/%d/%y"), DateOrder::MonthFirst);
    }

    #[test]
    fn a_day_before_month_format_writes_the_day_first() {
        assert_eq!(date_order("%d.%m.%Y"), DateOrder::DayFirst);
        assert_eq!(date_order("%-d. %b %Y"), DateOrder::DayFirst);
        assert_eq!(date_order("%Od/%Om/%Y"), DateOrder::DayFirst);
    }

    #[test]
    fn a_doubled_percent_is_not_a_day_or_month_field() {
        assert_eq!(date_order("%%d %m"), DateOrder::MonthFirst);
        assert_eq!(date_order(""), DateOrder::MonthFirst);
    }

    #[test]
    fn a_posix_time_format_with_a_24_hour_spec_uses_that_clock() {
        assert_eq!(clock_from_format("%H:%M:%S"), Clock::TwentyFourHour);
        assert_eq!(clock_from_format("%k:%M"), Clock::TwentyFourHour);
        assert_eq!(clock_from_format("%R"), Clock::TwentyFourHour);
        assert_eq!(clock_from_format("%T"), Clock::TwentyFourHour);
        assert_eq!(clock_from_format("%OH:%M"), Clock::TwentyFourHour);
    }

    #[test]
    fn a_posix_time_format_with_a_meridian_uses_a_12_hour_clock() {
        assert_eq!(clock_from_format("%I:%M:%S %p"), Clock::TwelveHour);
        assert_eq!(clock_from_format("%l:%M %P"), Clock::TwelveHour);
        assert_eq!(clock_from_format("%r"), Clock::TwelveHour);
        assert_eq!(clock_from_format(""), Clock::TwelveHour);
        assert_eq!(clock_from_format("no spec"), Clock::TwelveHour);
    }

    #[test]
    fn a_12_hour_marker_wins_when_a_format_names_both_clocks() {
        assert_eq!(clock_from_format("%H:%M %p"), Clock::TwelveHour);
    }

    #[test]
    fn format_time_drops_the_leading_zero_and_follows_the_clock() {
        let morning = NaiveTime::from_hms_opt(9, 5, 0).unwrap();
        let afternoon = NaiveTime::from_hms_opt(14, 30, 0).unwrap();
        let midnight = NaiveTime::from_hms_opt(0, 0, 0).unwrap();
        let noon = NaiveTime::from_hms_opt(12, 0, 0).unwrap();
        assert_eq!(format_time(morning, Clock::TwelveHour), "9:05 AM");
        assert_eq!(format_time(afternoon, Clock::TwelveHour), "2:30 PM");
        assert_eq!(format_time(midnight, Clock::TwelveHour), "12:00 AM");
        assert_eq!(format_time(noon, Clock::TwelveHour), "12:00 PM");
        assert_eq!(format_time(morning, Clock::TwentyFourHour), "9:05");
        assert_eq!(format_time(afternoon, Clock::TwentyFourHour), "14:30");
        assert_eq!(format_time(midnight, Clock::TwentyFourHour), "0:00");
        assert_eq!(format_time(noon, Clock::TwentyFourHour), "12:00");
    }

    #[test]
    fn an_hour_label_follows_the_clock() {
        assert_eq!(hour_label(0, Clock::TwelveHour), "12 AM");
        assert_eq!(hour_label(9, Clock::TwelveHour), "9 AM");
        assert_eq!(hour_label(12, Clock::TwelveHour), "12 PM");
        assert_eq!(hour_label(13, Clock::TwelveHour), "1 PM");
        assert_eq!(hour_label(0, Clock::TwentyFourHour), "0:00");
        assert_eq!(hour_label(9, Clock::TwentyFourHour), "9:00");
        assert_eq!(hour_label(13, Clock::TwentyFourHour), "13:00");
        assert_eq!(hour_label(23, Clock::TwentyFourHour), "23:00");
    }

    #[test]
    fn a_long_date_keeps_month_first_order_for_an_american_locale() {
        assert_eq!(
            long_date(&october_eleventh(), DateOrder::MonthFirst),
            "Sunday, October 11, 2026"
        );
    }

    #[test]
    fn a_long_date_writes_the_day_before_the_month_when_the_locale_does() {
        assert_eq!(
            long_date(&october_eleventh(), DateOrder::DayFirst),
            "Sunday, 11 October 2026"
        );
    }

    #[test]
    fn a_notification_date_drops_the_year_and_follows_the_locale_order() {
        let date = NamedDate {
            weekday: "Thursday".into(),
            month: "July".into(),
            day: 23,
            ..october_eleventh()
        };
        assert_eq!(
            weekday_and_date(&date, DateOrder::MonthFirst),
            "Thursday, July 23"
        );
        assert_eq!(
            weekday_and_date(&date, DateOrder::DayFirst),
            "Thursday, 23 July"
        );
    }

    #[test]
    fn an_account_update_follows_the_locale_date_order() {
        assert_eq!(
            updated_stamp("Oct", 26, DateOrder::MonthFirst, "4:07 PM"),
            "Oct 26, 4:07 PM"
        );
        assert_eq!(
            updated_stamp("Oct", 26, DateOrder::DayFirst, "4:07 PM"),
            "26 Oct, 4:07 PM"
        );
    }

    #[test]
    fn a_short_date_follows_the_locale_order() {
        let date = NamedDate {
            weekday_abbrev: "Mon".into(),
            month_abbrev: "Aug".into(),
            day: 10,
            year: 2026,
            ..october_eleventh()
        };
        assert_eq!(
            short_date(&date, DateOrder::MonthFirst, true),
            "Mon, Aug 10, 2026"
        );
        assert_eq!(
            short_date(&date, DateOrder::MonthFirst, false),
            "Mon, Aug 10"
        );
        assert_eq!(
            short_date(&date, DateOrder::DayFirst, true),
            "Mon, 10 Aug 2026"
        );
        assert_eq!(short_date(&date, DateOrder::DayFirst, false), "Mon, 10 Aug");
    }

    #[test]
    fn a_week_inside_one_month_is_written_once() {
        let start = NamedDate {
            month_abbrev: "Oct".into(),
            month_number: 10,
            day: 5,
            year: 2026,
            ..october_eleventh()
        };
        let end = NamedDate {
            day: 11,
            ..start.clone()
        };
        assert_eq!(
            week_range(&start, &end, DateOrder::MonthFirst),
            "Oct 5 – 11, 2026"
        );
        assert_eq!(
            week_range(&start, &end, DateOrder::DayFirst),
            "5 – 11 Oct 2026"
        );
    }

    #[test]
    fn a_week_across_two_months_names_both() {
        let start = NamedDate {
            month_abbrev: "Sep".into(),
            month_number: 9,
            day: 28,
            year: 2026,
            ..october_eleventh()
        };
        let end = NamedDate {
            month_abbrev: "Oct".into(),
            month_number: 10,
            day: 4,
            year: 2026,
            ..october_eleventh()
        };
        assert_eq!(
            week_range(&start, &end, DateOrder::MonthFirst),
            "Sep 28 – Oct 4, 2026"
        );
        assert_eq!(
            week_range(&start, &end, DateOrder::DayFirst),
            "28 Sep – 4 Oct 2026"
        );
    }
}
