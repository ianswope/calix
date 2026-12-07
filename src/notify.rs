//! Event alerts: the reminder choices offered by the event dialog, which
//! alerts come due in a tick window, and the notification text shown for
//! them. Pure logic — the GTK wiring (the minute tick and
//! `gio::Notification`) lives in `window/mod.rs`.

use crate::store::Event;
use chrono::{DateTime, Duration, Local, NaiveDate};

/// Setting key for the last wall-clock instant an alert sweep completed.
/// Persisted so a login launch can catch alerts that came due while Calix
/// was not running, without firing an unbounded backlog.
pub const CHECKPOINT_SETTING_KEY: &str = "last_alert_check";

/// Longest picker lead time is one day; looking back a little further still
/// catches this morning's alerts after a late login, but not last week's.
pub const CATCH_UP_LOOKBACK: Duration = Duration::hours(36);

/// The reminder choices offered by the event dialog, in picker order: the
/// label shown in the row and the alert's lead time in minutes before the
/// event start (`None` = no alert).
pub const ALERT_CHOICES: [(&str, Option<i64>); 7] = [
    ("No alert", None),
    ("At time of event", Some(0)),
    ("5 minutes before", Some(5)),
    ("10 minutes before", Some(10)),
    ("30 minutes before", Some(30)),
    ("1 hour before", Some(60)),
    ("1 day before", Some(1440)),
];

/// The reminder lead time for a picker selection.
pub fn from_picker_index(index: u32) -> Option<i64> {
    ALERT_CHOICES
        .get(index as usize)
        .and_then(|(_, minutes)| *minutes)
}

/// The picker position for a stored reminder. Only the dialog writes
/// reminders, so every stored value is on the list; anything else (a stray
/// hand-edited row) falls back to "No alert" rather than panicking.
pub fn picker_index(reminder: Option<i64>) -> u32 {
    ALERT_CHOICES
        .iter()
        .position(|(_, minutes)| *minutes == reminder)
        .unwrap_or(0) as u32
}

/// Events whose alert time falls in the half-open window `(after, up_to]`.
/// The minute tick passes contiguous windows, so an alert fires in exactly
/// one of them — even when a suspend/resume makes a tick late.
pub fn due_alerts(events: &[Event], after: DateTime<Local>, up_to: DateTime<Local>) -> Vec<Event> {
    events
        .iter()
        .filter(|event| {
            event
                .reminder_minutes
                .iter()
                .chain(event.additional_reminders.iter())
                .any(|&minutes| {
                    let alert_at = event.start - chrono::Duration::minutes(minutes);
                    after < alert_at && alert_at <= up_to
                })
        })
        .cloned()
        .collect()
}

/// The start of the half-open tick window `(after, now]`.
///
/// A stored checkpoint inside the lookback is used as-is, so adjacent ticks
/// stay contiguous. A missing or ancient checkpoint is clamped to
/// [`CATCH_UP_LOOKBACK`] before `now`, so a first launch or a long gap cannot
/// dump every historical reminder. A checkpoint in the future (clock jumped
/// backwards) collapses to `now`, producing an empty window rather than
/// re-firing.
pub fn alert_window(stored: Option<DateTime<Local>>, now: DateTime<Local>) -> DateTime<Local> {
    let floor = now - CATCH_UP_LOOKBACK;
    stored.unwrap_or(floor).clamp(floor, now)
}

/// The checkpoint to persist after a sweep. A failed query must keep the
/// previous value so that window is retried instead of skipped forever.
pub fn next_checkpoint(
    query_succeeded: bool,
    previous: DateTime<Local>,
    now: DateTime<Local>,
) -> DateTime<Local> {
    if query_succeeded { now } else { previous }
}

/// Body text for an event alert, e.g. "Today at 9:05 AM — Suite 210" or
/// "Tomorrow, all day". Starts further out (a 1-day alert can precede a
/// Monday event by a weekend) show the weekday and date instead. `clock`
/// is the locale's, passed in so this module stays free of GTK.
pub fn notification_body(
    event: &Event,
    now: DateTime<Local>,
    clock: crate::date_util::Clock,
    format_date: impl Fn(NaiveDate) -> String,
) -> String {
    let day = match (event.start.date_naive() - now.date_naive()).num_days() {
        0 => "Today".to_string(),
        1 => "Tomorrow".to_string(),
        _ => format_date(event.start.date_naive()),
    };
    let when = if event.all_day {
        format!("{day}, all day")
    } else {
        format!(
            "{day} at {}",
            crate::date_util::format_time(event.start.time(), clock)
        )
    };
    match &event.location {
        Some(location) => format!("{when} — {location}"),
        None => when,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::date_util::Clock;
    use chrono::TimeZone;

    fn at(y: i32, m: u32, d: u32, hour: u32, min: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, m, d, hour, min, 0).unwrap()
    }

    fn event_at(start: DateTime<Local>, reminder_minutes: Option<i64>) -> Event {
        Event {
            id: 1,
            calendar_id: 1,
            calendar_name: "Local".into(),
            calendar_color: "#3584e4".into(),
            account_provider: None,
            account_provider_id: None,
            account_token_key: None,
            google_calendar_id: None,
            title: "Dentist".into(),
            start,
            end: start + chrono::Duration::hours(1),
            all_day: false,
            location: None,
            notes: None,
            google_event_id: None,
            icloud_event_id: None,
            account_server_url: None,
            attendees: Vec::new(),
            recurrence: None,
            reminder_minutes,
            additional_reminders: Vec::new(),

            instance_of: None,
            original_start: None,
            cancelled: false,
        }
    }

    #[test]
    fn every_reminder_fires_in_its_own_window_without_duplicate_alerts() {
        let start = at(2026, 10, 23, 12, 0);
        let mut event = event_at(start, Some(10));
        event.additional_reminders = vec![60, 60, 10];
        assert_eq!(
            due_alerts(
                &[event.clone()],
                start - Duration::minutes(61),
                start - Duration::minutes(60)
            )
            .len(),
            1
        );
        assert_eq!(
            due_alerts(
                &[event.clone()],
                start - Duration::minutes(11),
                start - Duration::minutes(10)
            )
            .len(),
            1
        );
        assert!(
            due_alerts(
                &[event],
                start - Duration::minutes(60),
                start - Duration::minutes(11)
            )
            .is_empty()
        );
    }

    #[test]
    fn every_alert_choice_round_trips_through_its_picker_index() {
        for (index, (_, minutes)) in ALERT_CHOICES.iter().enumerate() {
            assert_eq!(from_picker_index(index as u32), *minutes);
            assert_eq!(picker_index(*minutes), index as u32);
        }
    }

    #[test]
    fn unlisted_reminder_values_fall_back_to_no_alert() {
        assert_eq!(picker_index(Some(17)), 0);
        assert_eq!(from_picker_index(99), None);
    }

    #[test]
    fn an_alert_fires_when_its_lead_time_enters_the_tick_window() {
        let event = event_at(at(2026, 7, 20, 10, 0), Some(10));
        let due = due_alerts(
            std::slice::from_ref(&event),
            at(2026, 7, 20, 9, 49),
            at(2026, 7, 20, 9, 50),
        );
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, event.id);
    }

    #[test]
    fn an_alert_fires_in_exactly_one_of_two_adjacent_windows() {
        // Alert time 10:00 sharp: on the boundary between (9:59, 10:00] and
        // (10:00, 10:01], it belongs to the earlier window only.
        let event = event_at(at(2026, 7, 20, 10, 0), Some(0));
        let earlier = due_alerts(
            std::slice::from_ref(&event),
            at(2026, 7, 20, 9, 59),
            at(2026, 7, 20, 10, 0),
        );
        let later = due_alerts(
            std::slice::from_ref(&event),
            at(2026, 7, 20, 10, 0),
            at(2026, 7, 20, 10, 1),
        );
        assert_eq!(earlier.len(), 1);
        assert!(later.is_empty());
    }

    #[test]
    fn events_without_a_reminder_never_fire() {
        let event = event_at(at(2026, 7, 20, 10, 0), None);
        let due = due_alerts(
            std::slice::from_ref(&event),
            at(2026, 7, 20, 9, 0),
            at(2026, 7, 20, 11, 0),
        );
        assert!(due.is_empty());
    }

    #[test]
    fn an_alert_already_past_at_the_window_start_does_not_fire() {
        let event = event_at(at(2026, 7, 20, 10, 0), Some(10));
        let due = due_alerts(
            std::slice::from_ref(&event),
            at(2026, 7, 20, 9, 51),
            at(2026, 7, 20, 9, 52),
        );
        assert!(due.is_empty());
    }

    #[test]
    fn notification_body_says_today_with_the_start_time() {
        let event = event_at(at(2026, 7, 20, 14, 30), Some(10));
        let body = notification_body(
            &event,
            at(2026, 7, 20, 14, 20),
            Clock::TwelveHour,
            english_date,
        );
        assert_eq!(body, "Today at 2:30 PM");
    }

    #[test]
    fn notification_body_appends_the_location_when_set() {
        let mut event = event_at(at(2026, 7, 20, 9, 5), Some(5));
        event.location = Some("Suite 210".into());
        let body = notification_body(
            &event,
            at(2026, 7, 20, 9, 0),
            Clock::TwelveHour,
            english_date,
        );
        assert_eq!(body, "Today at 9:05 AM — Suite 210");
    }

    #[test]
    fn notification_body_for_an_all_day_event_tomorrow_skips_the_time() {
        let mut event = event_at(at(2026, 7, 21, 0, 0), Some(1440));
        event.all_day = true;
        let body = notification_body(
            &event,
            at(2026, 7, 20, 0, 0),
            Clock::TwelveHour,
            english_date,
        );
        assert_eq!(body, "Tomorrow, all day");
    }

    #[test]
    fn a_recent_checkpoint_is_used_as_the_window_start() {
        let now = at(2026, 8, 21, 9, 0);
        let stored = at(2026, 8, 21, 8, 59);
        assert_eq!(alert_window(Some(stored), now), stored);
    }

    #[test]
    fn a_missing_checkpoint_looks_back_only_a_bounded_window() {
        let now = at(2026, 8, 21, 9, 0);
        assert_eq!(alert_window(None, now), now - CATCH_UP_LOOKBACK);
    }

    #[test]
    fn an_ancient_checkpoint_is_clamped_to_the_lookback() {
        let now = at(2026, 8, 21, 9, 0);
        let stored = at(2026, 7, 1, 9, 0);
        assert_eq!(alert_window(Some(stored), now), now - CATCH_UP_LOOKBACK);
    }

    #[test]
    fn a_checkpoint_in_the_future_collapses_to_an_empty_window() {
        let now = at(2026, 8, 21, 9, 0);
        let stored = at(2026, 8, 21, 10, 0);
        assert_eq!(alert_window(Some(stored), now), now);
    }

    #[test]
    fn a_failed_query_does_not_advance_the_checkpoint() {
        let previous = at(2026, 8, 21, 8, 0);
        let now = at(2026, 8, 21, 9, 0);
        assert_eq!(next_checkpoint(false, previous, now), previous);
        assert_eq!(next_checkpoint(true, previous, now), now);
    }

    #[test]
    fn notification_body_beyond_tomorrow_names_the_weekday_and_date() {
        // A 1-day alert for a Monday 9:00 AM event fires Sunday morning —
        // "Tomorrow" would be right, but a hand-moved clock or suspend can
        // stretch the gap past a day, so the fallback must stay readable.
        let event = event_at(at(2026, 7, 23, 9, 0), Some(1440));
        let body = notification_body(
            &event,
            at(2026, 7, 20, 9, 0),
            Clock::TwelveHour,
            english_date,
        );
        assert_eq!(body, "Thursday, July 23 at 9:00 AM");
    }

    #[test]
    fn notification_body_uses_the_date_text_it_is_given() {
        let event = event_at(at(2026, 7, 23, 9, 0), Some(1440));
        let body = notification_body(&event, at(2026, 7, 20, 9, 0), Clock::TwelveHour, |_| {
            "czwartek, 23 lipca".to_string()
        });
        assert_eq!(body, "czwartek, 23 lipca at 9:00 AM");
    }

    #[test]
    fn notification_body_uses_a_24_hour_clock_when_asked() {
        let event = event_at(at(2026, 7, 20, 14, 30), Some(10));
        let body = notification_body(
            &event,
            at(2026, 7, 20, 14, 20),
            Clock::TwentyFourHour,
            english_date,
        );
        assert_eq!(body, "Today at 14:30");
    }

    fn english_date(date: NaiveDate) -> String {
        date.format("%A, %B %-d").to_string()
    }
}
