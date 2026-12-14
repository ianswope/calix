//! One-time imports of calendar files, independent of GTK and network access.

use crate::store::{EventDraft, Store};
use crate::subscription::SubscribedDocument;

/// Validate the whole file before any destination is changed. Feed sync is
/// deliberately tolerant of partial documents; a one-time import must not be.
pub fn parse(text: &str) -> Result<SubscribedDocument, String> {
    let text = text.trim_start_matches('\u{feff}');
    let mut stack = Vec::new();
    for line in crate::caldav::unfold_ics(text) {
        let line = line.trim();
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("BEGIN") {
                stack.push(value.to_ascii_uppercase());
            } else if key.eq_ignore_ascii_case("END")
                && stack.pop().as_deref() != Some(value.to_ascii_uppercase().as_str())
            {
                return Err("This calendar file has an incomplete component".into());
            }
        }
    }
    if !stack.is_empty() {
        return Err("This calendar file is incomplete".into());
    }
    let mut identities = std::collections::HashSet::new();
    for event in crate::caldav::ics_event_properties(text) {
        if let Some(uid) = event.props.get("UID") {
            let occurrence = event.props.get("RECURRENCE-ID");
            let identity = (
                uid.value.clone(),
                occurrence.map(|property| (property.value.clone(), property.tzid.clone())),
            );
            if !identities.insert(identity) {
                return Err(
                    "This file contains duplicate event identifiers. Nothing was imported.".into(),
                );
            }
        }
        if event.props.contains_key("RDATE") || event.props.contains_key("EXRULE") {
            return Err("This file uses recurrence dates that Calix cannot import yet".into());
        }
        for property in event.props.values().chain(event.exdates.iter()) {
            if let Some(zone) = &property.tzid
                && zone.parse::<chrono_tz::Tz>().is_err()
            {
                return Err(format!("This file uses an unsupported time zone: {zone}"));
            }
        }
    }
    let document = crate::subscription::parse_document("import", text)
        .map_err(|_| "Choose an iCalendar (.ics) file".to_string())?;
    if !document.complete {
        return Err(
            "Some events or recurrence rules in this file could not be read. Nothing was imported."
                .into(),
        );
    }
    if document.events.is_empty() {
        return Err("This calendar file contains no events to import".into());
    }
    Ok(document)
}

/// Provider creation supports ordinary events and recurrence rules, but not
/// exception resources. Refuse them before the first network write.
pub fn remote_drafts(document: &SubscribedDocument) -> Result<Vec<EventDraft>, String> {
    if document
        .events
        .iter()
        .any(|event| event.series_id.is_some())
    {
        return Err("This file has changed or excluded occurrences. Choose a local calendar to preserve them; importing these to an online calendar is not supported yet.".into());
    }
    Ok(document
        .events
        .iter()
        .map(|event| {
            let mut draft = event.draft.clone();
            draft.attendees.clear();
            draft
        })
        .collect())
}

/// Store a complete local import atomically, resolving each exception's series
/// to the newly created row rather than retaining an identity from the file.
pub fn save_local(
    store: &Store,
    calendar_id: i64,
    document: &SubscribedDocument,
) -> Result<usize, String> {
    store
        .sync_batch(|| {
            let mut series = std::collections::HashMap::new();
            for event in document
                .events
                .iter()
                .filter(|event| event.series_id.is_none())
            {
                let id = store.create_event(calendar_id, &event.draft)?;
                series.insert(event.id.clone(), id);
            }
            for event in document
                .events
                .iter()
                .filter(|event| event.series_id.is_some())
            {
                let mut draft = event.draft.clone();
                draft.instance_of = Some(
                    *series
                        .get(event.series_id.as_ref().unwrap())
                        .ok_or(rusqlite::Error::InvalidQuery)?,
                );
                store.create_event(calendar_id, &draft)?;
            }
            Ok(series.len())
        })
        .map_err(|error| format!("Could not import events: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recurrence::Frequency;
    use chrono::{Duration, TimeZone, Utc};

    fn calendar(body: &str) -> String {
        format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n{body}END:VCALENDAR\r\n")
    }

    fn event(extra: &str) -> String {
        format!(
            "BEGIN:VEVENT\r\nUID:one\r\nDTSTART:20261214T150000Z\r\nDTEND:20261214T160000Z\r\nSUMMARY:Family\\, lunch\r\n{extra}END:VEVENT\r\n"
        )
    }

    #[test]
    fn importing_reads_event_details_and_weekly_recurrence() {
        let doc = parse(&calendar(&event(
            "RRULE:FREQ=WEEKLY\r\nLOCATION:Home\r\nDESCRIPTION:Bring food\r\n",
        )))
        .unwrap();
        let draft = &doc.events[0].draft;
        assert_eq!(draft.title, "Family, lunch");
        assert_eq!(draft.location.as_deref(), Some("Home"));
        assert_eq!(draft.notes.as_deref(), Some("Bring food"));
        assert_eq!(draft.recurrence, Some(Frequency::Weekly));
        assert_eq!(draft.end - draft.start, Duration::hours(1));
    }

    #[test]
    fn importing_keeps_an_all_day_events_exclusive_end() {
        let doc = parse(&calendar("BEGIN:VEVENT\r\nUID:holiday\r\nDTSTART;VALUE=DATE:20261214\r\nDTEND;VALUE=DATE:20261217\r\nEND:VEVENT\r\n")).unwrap();
        let draft = &doc.events[0].draft;
        assert!(draft.all_day);
        assert_eq!(
            (draft.end.date_naive() - draft.start.date_naive()).num_days(),
            3
        );
    }

    #[test]
    fn importing_refuses_empty_truncated_or_partly_unreadable_files() {
        for text in [
            "hello".into(),
            calendar(""),
            calendar(&event("")).replace("END:VCALENDAR", ""),
            calendar(&event("")).replace("END:VEVENT", ""),
            calendar(&event("")).replace("20261214T150000Z", "invalid"),
            calendar(&event("RRULE:FREQ=SECONDLY\r\n")),
        ] {
            assert!(parse(&text).is_err(), "{text}");
        }
    }

    #[test]
    fn importing_refuses_dates_or_timezones_it_cannot_preserve() {
        for extra in ["RDATE:20261222T150000Z\r\n", "EXRULE:FREQ=WEEKLY\r\n"] {
            assert!(parse(&calendar(&event(extra))).is_err());
        }
        let text = calendar(&event("")).replace(
            "DTSTART:20261214T150000Z",
            "DTSTART;TZID=Unrecognized/Zone:20261214T150000",
        );
        assert!(parse(&text).is_err());
    }

    #[test]
    fn importing_refuses_duplicate_event_ids_instead_of_silently_losing_events() {
        assert!(parse(&calendar(&(event("") + &event("")))).is_err());
    }

    #[test]
    fn a_failed_local_import_leaves_no_partial_events() {
        let mut doc = parse(&calendar(&event(
            "RRULE:FREQ=WEEKLY\r\nEXDATE:20261221T150000Z\r\n",
        )))
        .unwrap();
        doc.events[1].series_id = Some("missing series".into());
        let store = Store::open_in_memory().unwrap();
        assert!(save_local(&store, store.default_calendar_id(), &doc).is_err());
        let start = doc.events[0].draft.start;
        assert!(
            store
                .events_between(start, start + Duration::days(30))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn importing_converts_a_named_timezone_to_the_right_instant() {
        let text = calendar(&event("")).replace(
            "DTSTART:20261214T150000Z",
            "DTSTART;TZID=America/New_York:20261214T100000",
        );
        let doc = parse(&text).unwrap();
        assert_eq!(
            doc.events[0].draft.start.with_timezone(&Utc),
            Utc.with_ymd_and_hms(2026, 12, 14, 15, 0, 0).unwrap()
        );
    }

    #[test]
    fn importing_locally_preserves_excluded_dates_and_the_selected_calendar() {
        let doc = parse(&calendar(&event(
            "RRULE:FREQ=WEEKLY\r\nEXDATE:20261221T150000Z\r\n",
        )))
        .unwrap();
        let store = Store::open_in_memory().unwrap();
        let id = store.default_calendar_id();
        assert_eq!(save_local(&store, id, &doc).unwrap(), 1);
        let start = Utc
            .with_ymd_and_hms(2026, 12, 14, 0, 0, 0)
            .unwrap()
            .with_timezone(&chrono::Local);
        let events = store
            .events_between(start, start + Duration::days(20))
            .unwrap();
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|event| event.calendar_id == id));
        assert_eq!((events[1].start - events[0].start).num_days(), 14);
    }

    #[test]
    fn remote_imports_do_not_send_invitations_to_the_original_guests() {
        let doc = parse(&calendar(&event("ATTENDEE:mailto:guest@example.com\r\n"))).unwrap();
        assert_eq!(doc.events[0].draft.attendees.len(), 1);
        let drafts = remote_drafts(&doc).unwrap();
        assert_eq!(drafts.len(), 1);
        assert!(drafts[0].attendees.is_empty());
    }

    #[test]
    fn remote_imports_refuse_exceptions_before_creating_any_events() {
        let doc = crate::subscription::parse_document(
            "import",
            &calendar(&event("RRULE:FREQ=WEEKLY\r\nEXDATE:20261221T150000Z\r\n")),
        )
        .unwrap();
        assert!(remote_drafts(&doc).unwrap_err().contains("local calendar"));
    }
}
