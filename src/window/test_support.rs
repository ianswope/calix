//! Fixtures shared by the window tests.

use super::*;

use chrono::TimeZone;

pub(super) fn local_midnight(year: i32, month: u32, day: u32) -> DateTime<Local> {
    Local
        .with_ymd_and_hms(year, month, day, 0, 0, 0)
        .single()
        .expect("unambiguous local midnight")
}

pub(super) fn local_at(year: i32, month: u32, day: u32, hour: u32) -> DateTime<Local> {
    Local
        .with_ymd_and_hms(year, month, day, hour, 0, 0)
        .single()
        .expect("unambiguous local time")
}

pub(super) fn test_event(start: DateTime<Local>, end: DateTime<Local>, all_day: bool) -> Event {
    Event {
        id: 1,
        calendar_id: 1,
        calendar_name: "Test".to_string(),
        calendar_color: "#3584e4".to_string(),
        account_provider: None,
        account_provider_id: None,
        account_token_key: None,
        google_calendar_id: None,
        title: "Trip".to_string(),
        start,
        end,
        all_day,
        location: None,
        notes: None,
        google_event_id: None,
        icloud_event_id: None,
        account_server_url: None,
        attendees: Vec::new(),
        recurrence: None,
        reminder_minutes: None,
        additional_reminders: Vec::new(),

        instance_of: None,
        original_start: None,
        cancelled: false,
    }
}
