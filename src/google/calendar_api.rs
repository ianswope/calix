use crate::store::Attendee;
use chrono::Datelike;
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
use oauth2::reqwest;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, Deserialize)]
pub struct CalendarListEntry {
    pub id: String,
    pub summary: String,
    #[serde(rename = "backgroundColor")]
    pub background_color: Option<String>,
    pub primary: Option<bool>,
    /// Whether the user has this calendar shown in their Google Calendar
    /// UI. Missing means shown (Google omits it rather than send `true`
    /// for a calendar's default state in some cases); only an explicit
    /// `false` means the user hid it.
    pub selected: Option<bool>,
}

impl CalendarListEntry {
    pub fn is_visible(&self) -> bool {
        self.selected != Some(false)
    }
}

#[derive(Deserialize)]
struct CalendarListResponse {
    #[serde(default)]
    items: Vec<CalendarListEntry>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

/// Lists the calendars on the signed-in Google account.
pub fn list_calendars(access_token: &str) -> Result<Vec<CalendarListEntry>, String> {
    let url = Url::parse("https://www.googleapis.com/calendar/v3/users/me/calendarList")
        .map_err(|e| e.to_string())?;
    let mut calendars = Vec::new();
    let mut page_token: Option<String> = None;

    loop {
        let mut page_url = url.clone();
        if let Some(page_token) = &page_token {
            page_url
                .query_pairs_mut()
                .append_pair("pageToken", page_token);
        }
        let body = get(access_token, page_url.as_str())?;
        let parsed: CalendarListResponse =
            serde_json::from_str(&body).map_err(|e| e.to_string())?;
        calendars.extend(parsed.items);
        page_token = parsed.next_page_token;
        if page_token.is_none() {
            break;
        }
    }

    Ok(calendars)
}

#[derive(Debug, Deserialize)]
pub struct EventItem {
    pub id: String,
    pub summary: Option<String>,
    pub location: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default, rename = "eventType")]
    pub event_type: String,
    #[serde(rename = "conferenceData")]
    pub conference_data: Option<ConferenceData>,
    #[serde(default)]
    pub attendees: Vec<EventAttendee>,
    pub start: EventDateTime,
    pub end: EventDateTime,
    /// Present on expanded instances (`singleEvents=true`); names the series
    /// the occurrence belongs to so a local reminder on the master can be
    /// copied onto the new row.
    #[serde(default, rename = "recurringEventId")]
    pub recurring_event_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EventAttendee {
    /// Absent for resources like meeting rooms that Google identifies only by
    /// `displayName`; those are skipped rather than listed without an address.
    pub email: Option<String>,
    #[serde(rename = "displayName")]
    pub display_name: Option<String>,
    #[serde(rename = "responseStatus")]
    pub response_status: Option<String>,
    /// Meeting rooms and equipment, which aren't people and don't belong in an
    /// invitee list.
    #[serde(default)]
    pub resource: bool,
    #[serde(default, rename = "self")]
    pub is_self: bool,
}

/// Maps Google's `responseStatus` onto the vocabulary [`Attendee`] stores, so
/// the UI renders one set of words for both providers. `needsAction` becomes
/// `pending`; anything unrecognized is dropped rather than shown raw.
fn normalize_response_status(status: Option<&str>) -> Option<String> {
    match status? {
        "accepted" => Some("accepted".to_string()),
        "declined" => Some("declined".to_string()),
        "tentative" => Some("tentative".to_string()),
        "needsAction" => Some("pending".to_string()),
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
pub struct ConferenceData {
    #[serde(default, rename = "entryPoints")]
    entry_points: Vec<ConferenceEntryPoint>,
}

impl ConferenceData {
    pub fn join_links(&self) -> impl Iterator<Item = &str> {
        self.entry_points
            .iter()
            .filter(|entry| {
                matches!(
                    entry.entry_point_type.as_deref(),
                    Some("video") | Some("more")
                )
            })
            .map(|entry| entry.uri.as_str())
    }
}

#[derive(Debug, Deserialize)]
pub struct ConferenceEntryPoint {
    pub uri: String,
    #[serde(rename = "entryPointType")]
    entry_point_type: Option<String>,
}

impl EventItem {
    pub fn is_displayable_calendar_event(&self) -> bool {
        self.event_type.is_empty() || self.event_type == "default"
    }

    /// The event's human invitees, normalized for storage. Resources (rooms,
    /// equipment) and entries without an address are dropped.
    pub fn invitees(&self) -> Vec<Attendee> {
        self.attendees
            .iter()
            .filter(|attendee| !attendee.resource)
            .filter_map(|attendee| {
                let email = attendee.email.as_deref()?.trim();
                (!email.is_empty()).then(|| Attendee {
                    email: email.to_string(),
                    name: attendee
                        .display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned),
                    status: normalize_response_status(attendee.response_status.as_deref()),
                    is_self: attendee.is_self,
                })
            })
            .collect()
    }
}

#[derive(Debug, Deserialize)]
pub struct EventDateTime {
    /// Set (as `YYYY-MM-DD`) instead of `date_time` for all-day events.
    pub date: Option<String>,
    #[serde(rename = "dateTime")]
    pub date_time: Option<String>,
    #[serde(rename = "timeZone")]
    pub time_zone: Option<String>,
}

impl EventDateTime {
    /// The moment this represents, plus whether it was an all-day
    /// (date-only) value. Returns `None` if Google sent neither field,
    /// which shouldn't happen for a well-formed event.
    pub fn to_local(&self) -> Option<(DateTime<Local>, bool)> {
        if let Some(date_time) = &self.date_time {
            if let Ok(parsed) = DateTime::parse_from_rfc3339(date_time) {
                return Some((parsed.with_timezone(&Local), false));
            }
            let timezone = self.time_zone.as_deref()?.parse::<chrono_tz::Tz>().ok()?;
            let naive = NaiveDateTime::parse_from_str(date_time, "%Y-%m-%dT%H:%M:%S%.f").ok()?;
            let parsed = timezone.from_local_datetime(&naive).earliest()?;
            return Some((parsed.with_timezone(&Local), false));
        }
        let date = NaiveDate::parse_from_str(self.date.as_deref()?, "%Y-%m-%d").ok()?;
        Some((crate::date_util::local_day_start(date), true))
    }
}

#[derive(Deserialize)]
struct EventListResponse {
    #[serde(default)]
    items: Vec<EventItem>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

/// Lists events on `calendar_id` overlapping [`time_min`, `time_max`),
/// with recurring events expanded into individual instances (each with
/// its own event id, so upserting keyed on id naturally handles them).
/// Cancelled instances are filtered out.
pub fn list_events(
    access_token: &str,
    calendar_id: &str,
    time_min: DateTime<Local>,
    time_max: DateTime<Local>,
) -> Result<Vec<EventItem>, String> {
    // No trailing slash: `path_segments_mut().push()` appends *after* the
    // path's current last segment, so a trailing "/" here (an empty final
    // segment) would leave a stray "//" before `calendar_id` — which Google
    // 404s on.
    let mut url = Url::parse("https://www.googleapis.com/calendar/v3/calendars")
        .map_err(|e| e.to_string())?;
    url.path_segments_mut()
        .map_err(|_| "invalid calendar API base URL".to_string())?
        .push(calendar_id)
        .push("events");
    url.query_pairs_mut()
        .append_pair("timeMin", &time_min.to_rfc3339())
        .append_pair("timeMax", &time_max.to_rfc3339())
        .append_pair("singleEvents", "true")
        .append_pair("orderBy", "startTime")
        .append_pair("conferenceDataVersion", "1");

    let mut events = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let mut page_url = url.clone();
        if let Some(page_token) = &page_token {
            page_url
                .query_pairs_mut()
                .append_pair("pageToken", page_token);
        }
        let body = get(access_token, page_url.as_str())?;
        let parsed: EventListResponse = serde_json::from_str(&body).map_err(|e| e.to_string())?;
        events.extend(
            parsed
                .items
                .into_iter()
                .filter(|event| event.status != "cancelled")
                .filter(EventItem::is_displayable_calendar_event),
        );
        page_token = parsed.next_page_token;
        if page_token.is_none() {
            break;
        }
    }
    Ok(events)
}

fn get(access_token: &str, url: &str) -> Result<String, String> {
    let client = crate::http::client()?;
    let response = client
        .get(url)
        .bearer_auth(access_token)
        .send()
        .map_err(|e| e.to_string())?;

    let status = response.status();
    let body = response.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("Google API error ({status}): {body}"));
    }
    Ok(body)
}

pub fn update_event(
    access_token: &str,
    calendar_id: &str,
    event_id: &str,
    draft: &crate::store::EventDraft,
) -> Result<(), String> {
    let mut url = event_url(calendar_id, event_id)?;
    if !draft.attendees.is_empty() {
        url.query_pairs_mut().append_pair("sendUpdates", "all");
    }
    let body = GoogleEventPatch::from_draft(draft, false);
    request_json(
        access_token,
        reqwest::Method::PATCH,
        url.as_str(),
        Some(&body),
    )
}

/// Edits the master rather than re-anchoring it on the clicked occurrence.
///
/// Returns the series as it was, its exception events, and the master as the
/// patch leaves it — what an undo compares against and puts back.
pub fn update_series(
    access_token: &str,
    calendar_id: &str,
    series_id: &str,
    shift: crate::caldav::SeriesShift,
    draft: &crate::store::EventDraft,
) -> Result<(String, Vec<String>, String), String> {
    let url = event_url_notifying(calendar_id, series_id)?;
    let master: serde_json::Value =
        serde_json::from_str(&get(access_token, url.as_str())?).map_err(|e| e.to_string())?;
    let every_exception = exception_events(access_token, calendar_id, &master, true)?;
    if let Some(refusal) = series_move_refusal(shift, &every_exception) {
        return Err(refusal);
    }
    let exceptions = every_exception
        .iter()
        .filter(|event| event["status"].as_str() != Some("cancelled"))
        .map(|event| event.to_string())
        .collect();
    let patch = series_patch(&master, shift, draft)?;
    let mut request = crate::http::client()?
        .patch(url)
        .bearer_auth(access_token)
        .header("Content-Type", "application/json")
        .body(patch.to_string());
    if let Some(etag) = master["etag"].as_str() {
        request = request.header("If-Match", etag);
    }
    let response = request.send().map_err(|e| e.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "Google API error ({status}): {}",
            response.text().map_err(|e| e.to_string())?
        ));
    }
    let after = projected_master(&master, &patch);
    Ok((master.to_string(), exceptions, after.to_string()))
}

/// The master with `patch`'s fields laid over it. Recurrence stays the master's:
/// an all-events patch deliberately omits it so Google keeps the rule.
pub fn projected_master(
    master: &serde_json::Value,
    patch: &serde_json::Value,
) -> serde_json::Value {
    let mut projected = master.clone();
    if let Some(object) = projected.as_object_mut() {
        for key in ["summary", "location", "description", "start", "end"] {
            if let Some(value) = patch.get(key) {
                object.insert(key.to_string(), value.clone());
            }
        }
    }
    projected
}

/// Exception instances of `master_id` from an events list. The master itself
/// and every unrelated event are left out.
pub fn exceptions_of(master_id: &str, events: &[serde_json::Value]) -> Vec<serde_json::Value> {
    events
        .iter()
        .filter(|event| {
            event
                .get("recurringEventId")
                .and_then(|value| value.as_str())
                == Some(master_id)
        })
        .cloned()
        .collect()
}

/// A Google event body an `events.import` will take. Read-only fields the GET
/// included are dropped; `id` is set when the caller knows the one to reuse.
pub fn importable_event(event: &serde_json::Value, id: Option<&str>) -> serde_json::Value {
    let mut body = serde_json::Map::new();
    for key in [
        "iCalUID",
        "summary",
        "location",
        "description",
        "start",
        "end",
        "recurrence",
        "recurringEventId",
        "originalStartTime",
        "status",
    ] {
        if let Some(value) = event.get(key) {
            body.insert(key.to_string(), value.clone());
        }
    }
    if let Some(id) = id {
        body.insert("id".to_string(), serde_json::Value::String(id.to_string()));
    } else if let Some(id) = event.get("id") {
        body.insert("id".to_string(), id.clone());
    }
    serde_json::Value::Object(body)
}

/// The PATCH that puts a stored master back, including a null where a field
/// the edit may have filled is absent — otherwise Google would keep the new
/// location. Recurrence is sent only when we have it, so a body that never
/// carried the rule cannot wipe one.
pub fn master_restore_body(master: &serde_json::Value) -> serde_json::Value {
    let mut body = serde_json::Map::new();
    for key in ["summary", "location", "description", "start", "end"] {
        body.insert(
            key.to_string(),
            master.get(key).cloned().unwrap_or(serde_json::Value::Null),
        );
    }
    if let Some(recurrence) = master.get("recurrence") {
        body.insert("recurrence".to_string(), recurrence.clone());
    }
    serde_json::Value::Object(body)
}

/// The JSON body `create_event` posts, kept so undoing that create can
/// recognise the series Google stored.
pub fn created_event_json(draft: &crate::store::EventDraft) -> Result<String, String> {
    serde_json::to_string(&GoogleEventPatch::from_draft(draft, true)).map_err(|e| e.to_string())
}

/// The series master and its exception events, or `None` when Google no longer
/// has the master.
pub fn load_series(
    access_token: &str,
    calendar_id: &str,
    series_id: &str,
) -> Result<Option<(String, Vec<String>)>, String> {
    let Some(master) = get_event(access_token, calendar_id, series_id)? else {
        return Ok(None);
    };
    let exceptions = exception_events(access_token, calendar_id, &master, false)?
        .into_iter()
        .map(|event| event.to_string())
        .collect();
    Ok(Some((master.to_string(), exceptions)))
}

/// Deletes a series and returns the master and exceptions it removed.
pub fn delete_series(
    access_token: &str,
    calendar_id: &str,
    series_id: &str,
) -> Result<(String, Vec<String>), String> {
    let (master, exceptions) = load_series(access_token, calendar_id, series_id)?
        .ok_or_else(|| "That series is already gone".to_string())?;
    delete_event(access_token, calendar_id, series_id)?;
    Ok((master, exceptions))
}

/// Puts a stored master back onto a series that is still there.
pub fn restore_master(
    access_token: &str,
    calendar_id: &str,
    series_id: &str,
    master_json: &str,
) -> Result<(), String> {
    let master: serde_json::Value = serde_json::from_str(master_json).map_err(|e| e.to_string())?;
    let url = event_url_notifying(calendar_id, series_id)?;
    request_json(
        access_token,
        reqwest::Method::PATCH,
        url.as_str(),
        Some(&master_restore_body(&master)),
    )
}

/// Puts a deleted series back: the master, then each exception.
pub fn restore_series(
    access_token: &str,
    calendar_id: &str,
    series_id: &str,
    master_json: &str,
    exceptions: &[String],
) -> Result<(), String> {
    let master: serde_json::Value = serde_json::from_str(master_json).map_err(|e| e.to_string())?;
    import_event(
        access_token,
        calendar_id,
        &importable_event(&master, Some(series_id)),
    )?;
    for exception in exceptions {
        let event: serde_json::Value =
            serde_json::from_str(exception).map_err(|e| e.to_string())?;
        import_event(access_token, calendar_id, &importable_event(&event, None))?;
    }
    Ok(())
}

fn exception_events(
    access_token: &str,
    calendar_id: &str,
    master: &serde_json::Value,
    with_deleted: bool,
) -> Result<Vec<serde_json::Value>, String> {
    let Some(ical_uid) = master.get("iCalUID").and_then(|value| value.as_str()) else {
        return Ok(Vec::new());
    };
    let master_id = master
        .get("id")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let events = list_events_by_ical_uid(access_token, calendar_id, ical_uid, with_deleted)?;
    Ok(exceptions_of(master_id, &events))
}

/// Why an "all events" edit must not move this series, if it must not.
///
/// Google names each changed or deleted occurrence by its original start
/// (`originalStartTime`), and a PATCH to the master leaves those where they
/// were: a deleted week comes back at the new time and a retitled one shows as
/// an ordinary instance. Calix cannot re-key them reliably, so a move waits for
/// Google Calendar, which can. Retitling moves nothing, so it goes ahead.
fn series_move_refusal(
    shift: crate::caldav::SeriesShift,
    exceptions: &[serde_json::Value],
) -> Option<String> {
    (!shift.is_zero() && !exceptions.is_empty()).then(|| {
        "This series has occurrences that were changed or deleted one at a time. \
         Move it in Google Calendar, which carries those along; you can still \
         rename it here."
            .to_string()
    })
}

fn get_event(
    access_token: &str,
    calendar_id: &str,
    event_id: &str,
) -> Result<Option<serde_json::Value>, String> {
    let url = event_url(calendar_id, event_id)?;
    let client = crate::http::client()?;
    let response = client
        .get(url)
        .bearer_auth(access_token)
        .send()
        .map_err(|e| e.to_string())?;
    let status = response.status();
    if status.as_u16() == 404 || status.as_u16() == 410 {
        return Ok(None);
    }
    let body = response.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("Google API error ({status}): {body}"));
    }
    serde_json::from_str(&body)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// Every event sharing `ical_uid`. `with_deleted` also lists cancelled ones,
/// which is how Google records an occurrence deleted from a series.
fn list_events_by_ical_uid(
    access_token: &str,
    calendar_id: &str,
    ical_uid: &str,
    with_deleted: bool,
) -> Result<Vec<serde_json::Value>, String> {
    let mut url = Url::parse("https://www.googleapis.com/calendar/v3/calendars")
        .map_err(|e| e.to_string())?;
    url.path_segments_mut()
        .map_err(|_| "invalid calendar API base URL".to_string())?
        .push(calendar_id)
        .push("events");
    url.query_pairs_mut()
        .append_pair("iCalUID", ical_uid)
        .append_pair("singleEvents", "false")
        .append_pair("maxResults", "250");
    if with_deleted {
        url.query_pairs_mut().append_pair("showDeleted", "true");
    }
    let mut events = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let mut page_url = url.clone();
        if let Some(page_token) = &page_token {
            page_url
                .query_pairs_mut()
                .append_pair("pageToken", page_token);
        }
        let body = get(access_token, page_url.as_str())?;
        let parsed: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
        if let Some(items) = parsed.get("items").and_then(|items| items.as_array()) {
            events.extend(items.iter().cloned());
        }
        page_token = parsed
            .get("nextPageToken")
            .and_then(|token| token.as_str())
            .map(str::to_string);
        if page_token.is_none() {
            break;
        }
    }
    Ok(events)
}

fn import_event(
    access_token: &str,
    calendar_id: &str,
    event: &serde_json::Value,
) -> Result<(), String> {
    let mut url = Url::parse("https://www.googleapis.com/calendar/v3/calendars")
        .map_err(|e| e.to_string())?;
    url.path_segments_mut()
        .map_err(|_| "invalid calendar API base URL".to_string())?
        .push(calendar_id)
        .push("events")
        .push("import");
    request_json(
        access_token,
        reqwest::Method::POST,
        url.as_str(),
        Some(event),
    )
}

fn series_patch(
    master: &serde_json::Value,
    shift: crate::caldav::SeriesShift,
    draft: &crate::store::EventDraft,
) -> Result<serde_json::Value, String> {
    let mut patch = serde_json::to_value(GoogleEventPatch::from_draft(draft, false))
        .map_err(|e| e.to_string())?;
    // An expanded occurrence has no rule of its own. Preserve even rules Calix
    // cannot author, along with the master's exception dates and invitees.
    patch.as_object_mut().unwrap().remove("recurrence");
    // ...but a moved series takes its UNTIL and exclusion dates along, which
    // are named by the old start times. Sent only when that changes a line,
    // so a rule with neither goes untouched.
    if let Some(lines) = master["recurrence"].as_array() {
        let shifted = lines
            .iter()
            .map(|line| {
                let line = line.as_str().unwrap_or_default();
                crate::caldav::shift_recurrence_property(line, shift)
                    .unwrap_or_else(|| line.to_string())
            })
            .collect::<Vec<_>>();
        if lines.iter().zip(&shifted).any(|(line, new)| line != new) {
            patch["recurrence"] = serde_json::json!(shifted);
        }
    }
    let start: EventDateTime =
        serde_json::from_value(master["start"].clone()).map_err(|e| e.to_string())?;
    if let Some(date) = start.date {
        if !draft.all_day {
            return Err(
                "Change the series time type in Google Calendar before editing it here".into(),
            );
        }
        let day = NaiveDate::parse_from_str(&date, "%Y-%m-%d").map_err(|e| e.to_string())?
            + chrono::Duration::days(shift.wall_clock.num_days());
        let span = (draft.end.date_naive() - draft.start.date_naive())
            .num_days()
            .max(1);
        patch["start"] = serde_json::json!({"date": day.to_string()});
        patch["end"] =
            serde_json::json!({"date": (day + chrono::Duration::days(span)).to_string()});
    } else {
        if draft.all_day {
            return Err(
                "Change the series time type in Google Calendar before editing it here".into(),
            );
        }
        let zone_name = start
            .time_zone
            .as_deref()
            .ok_or("Google series has no time zone")?;
        let zone = zone_name
            .parse::<chrono_tz::Tz>()
            .map_err(|e| e.to_string())?;
        let (instant, _) = start
            .to_local()
            .ok_or("Google series has no readable start")?;
        let shifted = instant.with_timezone(&zone).naive_local() + shift.wall_clock;
        let instant = crate::date_util::resolve_forward(&zone, shifted);
        let end = instant + (draft.end - draft.start);
        patch["start"] =
            serde_json::json!({"dateTime": instant.to_rfc3339(), "timeZone": zone_name});
        patch["end"] = serde_json::json!({"dateTime": end.to_rfc3339(), "timeZone": zone_name});
    }
    Ok(patch)
}

/// Changes only the signed-in user's reply while preserving every invitee.
pub fn respond_to_event(
    access_token: &str,
    calendar_id: &str,
    event_id: &str,
    attendees: &[Attendee],
    response: &str,
) -> Result<(), String> {
    let mut attendees = attendees.to_vec();
    let Some(me) = attendees.iter_mut().find(|attendee| attendee.is_self) else {
        return Err("Google did not identify your invitation on this event".to_string());
    };
    me.status = Some(response.to_string());
    let url = event_url_notifying(calendar_id, event_id)?;
    let body = serde_json::json!({
        "attendees": attendees.iter().map(|attendee| serde_json::json!({
            "email": attendee.email,
            "displayName": attendee.name,
            "responseStatus": attendee.status.as_deref().map(google_response_status).unwrap_or("needsAction")
        })).collect::<Vec<_>>()
    });
    request_json(
        access_token,
        reqwest::Method::PATCH,
        url.as_str(),
        Some(&body),
    )
}

fn google_response_status(status: &str) -> &str {
    match status {
        "accepted" => "accepted",
        "declined" => "declined",
        "tentative" => "tentative",
        _ => "needsAction",
    }
}

pub fn create_event(
    access_token: &str,
    calendar_id: &str,
    draft: &crate::store::EventDraft,
) -> Result<String, String> {
    let mut url = Url::parse("https://www.googleapis.com/calendar/v3/calendars")
        .map_err(|e| e.to_string())?;
    url.path_segments_mut()
        .map_err(|_| "invalid calendar API base URL".to_string())?
        .push(calendar_id)
        .push("events");
    if !draft.attendees.is_empty() {
        url.query_pairs_mut().append_pair("sendUpdates", "all");
    }
    let client = crate::http::client()?;
    let body = serde_json::to_string(&GoogleEventPatch::from_draft(draft, true))
        .map_err(|e| e.to_string())?;
    let response = client
        .post(url)
        .bearer_auth(access_token)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .map_err(|e| e.to_string())?;
    let status = response.status();
    let body = response.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("Google API error ({status}): {body}"));
    }
    serde_json::from_str::<serde_json::Value>(&body)
        .map_err(|e| e.to_string())?
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "Google created an event without an ID".to_string())
}

pub fn delete_event(access_token: &str, calendar_id: &str, event_id: &str) -> Result<(), String> {
    let url = event_url(calendar_id, event_id)?;
    request_json::<()>(access_token, reqwest::Method::DELETE, url.as_str(), None)
}

fn event_url(calendar_id: &str, event_id: &str) -> Result<Url, String> {
    let mut url = Url::parse("https://www.googleapis.com/calendar/v3/calendars")
        .map_err(|e| e.to_string())?;
    url.path_segments_mut()
        .map_err(|_| "invalid calendar API base URL".to_string())?
        .push(calendar_id)
        .push("events")
        .push(event_id);
    Ok(url)
}

fn event_url_notifying(calendar_id: &str, event_id: &str) -> Result<Url, String> {
    let mut url = event_url(calendar_id, event_id)?;
    url.query_pairs_mut().append_pair("sendUpdates", "all");
    Ok(url)
}

fn request_json<T: Serialize>(
    access_token: &str,
    method: reqwest::Method,
    url: &str,
    body: Option<&T>,
) -> Result<(), String> {
    let client = crate::http::client()?;
    let mut request = client.request(method, url).bearer_auth(access_token);
    if let Some(body) = body {
        request = request
            .header("Content-Type", "application/json")
            .body(serde_json::to_string(body).map_err(|e| e.to_string())?);
    }
    let response = request.send().map_err(|e| e.to_string())?;
    let status = response.status();
    let body = response.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("Google API error ({status}): {body}"));
    }
    Ok(())
}

#[derive(Serialize)]
struct GoogleEventPatch {
    summary: String,
    location: Option<String>,
    description: Option<String>,
    start: GoogleEventDateTime,
    end: GoogleEventDateTime,
    // Omitted entirely for a one-off event so its payload is byte-for-byte what
    // Calix sent before recurrence existed (also leaves an expanded instance's
    // PATCH untouched). A recurring event sends `["RRULE:FREQ=…"]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    recurrence: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attendees: Vec<GoogleEventAttendeePatch>,
}

#[derive(Serialize)]
struct GoogleEventAttendeePatch {
    email: String,
}

impl GoogleEventPatch {
    fn from_draft(draft: &crate::store::EventDraft, include_attendees: bool) -> Self {
        Self {
            summary: draft.title.clone(),
            location: draft.location.clone(),
            description: draft.notes.clone(),
            start: GoogleEventDateTime::from_start(draft),
            end: GoogleEventDateTime::from_end(draft),
            recurrence: draft.recurrence.map(|freq| {
                vec![format!(
                    "RRULE:{}",
                    freq.to_provider_rrule(draft.all_day, &draft.start)
                )]
            }),
            attendees: draft
                .attendees
                .iter()
                .filter(|_| include_attendees)
                .filter(|attendee| !attendee.is_self)
                .map(|attendee| GoogleEventAttendeePatch {
                    email: attendee.email.clone(),
                })
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct GoogleEventDateTime {
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    #[serde(rename = "dateTime", skip_serializing_if = "Option::is_none")]
    date_time: Option<String>,
}

impl GoogleEventDateTime {
    fn from_start(draft: &crate::store::EventDraft) -> Self {
        if draft.all_day {
            Self {
                date: Some(date_string(draft.start)),
                date_time: None,
            }
        } else {
            Self {
                date: None,
                date_time: Some(draft.start.to_rfc3339()),
            }
        }
    }

    fn from_end(draft: &crate::store::EventDraft) -> Self {
        if draft.all_day {
            Self {
                date: Some(date_string(draft.end)),
                date_time: None,
            }
        } else {
            Self {
                date: None,
                date_time: Some(draft.end.to_rfc3339()),
            }
        }
    }
}

fn date_string(date: DateTime<Local>) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series_fixture() -> (serde_json::Value, crate::store::EventDraft) {
        let master = serde_json::json!({
            "start": {"dateTime": "2026-03-01T09:00:00-05:00", "timeZone": "America/New_York"},
            "end": {"dateTime": "2026-03-01T10:00:00-05:00", "timeZone": "America/New_York"},
            "recurrence": ["RRULE:FREQ=WEEKLY;COUNT=20"]
        });
        let start = DateTime::parse_from_rfc3339("2026-03-15T10:00:00-04:00")
            .unwrap()
            .with_timezone(&Local);
        (
            master,
            crate::store::EventDraft {
                title: "Moved".into(),
                start,
                end: start + chrono::Duration::hours(2),
                all_day: false,
                location: None,
                notes: None,
                recurrence: None,
                reminder_minutes: None,
                additional_reminders: Vec::new(),
                attendees: Vec::new(),

                instance_of: None,
                original_start: None,
                cancelled: false,
            },
        )
    }

    #[test]
    fn editing_a_google_series_shifts_the_master_in_its_zone_and_keeps_its_rule() {
        let (master, draft) = series_fixture();
        let shift = crate::caldav::SeriesShift::between(
            draft.start - chrono::Duration::hours(1),
            draft.start,
        );
        let patch = series_patch(&master, shift, &draft).unwrap();
        assert_eq!(patch["start"]["dateTime"], "2026-03-01T10:00:00-05:00");
        assert_eq!(patch["end"]["dateTime"], "2026-03-01T12:00:00-05:00");
        assert_eq!(patch["start"]["timeZone"], "America/New_York");
        assert!(
            patch.get("recurrence").is_none(),
            "PATCH must preserve the provider's rule"
        );
    }

    #[test]
    fn moving_a_google_series_takes_its_end_date_and_exclusions_along() {
        let (mut master, draft) = series_fixture();
        master["recurrence"] = serde_json::json!([
            "RRULE:FREQ=WEEKLY;UNTIL=20260329T140000Z",
            "EXDATE;TZID=America/New_York:20260308T090000"
        ]);
        let shift = crate::caldav::SeriesShift::between(
            draft.start - chrono::Duration::hours(1),
            draft.start,
        );
        let patch = series_patch(&master, shift, &draft).unwrap();
        assert_eq!(
            patch["recurrence"],
            serde_json::json!([
                "RRULE:FREQ=WEEKLY;UNTIL=20260329T150000Z",
                "EXDATE;TZID=America/New_York:20260308T100000"
            ])
        );
    }

    #[test]
    fn a_google_series_with_changed_or_deleted_occurrences_is_not_moved_here() {
        let (_, draft) = series_fixture();
        let moved = crate::caldav::SeriesShift::between(
            draft.start - chrono::Duration::hours(1),
            draft.start,
        );
        let unmoved = crate::caldav::SeriesShift::between(draft.start, draft.start);
        let deleted = serde_json::json!({"id": "s_20260308T140000Z", "status": "cancelled"});

        assert!(series_move_refusal(moved, std::slice::from_ref(&deleted)).is_some());
        // Retitling the series moves no occurrence, so its exceptions still match.
        assert!(series_move_refusal(unmoved, std::slice::from_ref(&deleted)).is_none());
        assert!(series_move_refusal(moved, &[]).is_none());
    }

    #[test]
    fn an_all_day_google_series_moves_by_civil_days_across_dst() {
        let (mut master, mut draft) = series_fixture();
        master["start"] = serde_json::json!({"date": "2026-03-01"});
        master["end"] = serde_json::json!({"date": "2026-03-02"});
        let zone = chrono_tz::America::New_York;
        let from = zone.with_ymd_and_hms(2026, 3, 8, 0, 0, 0).unwrap();
        let to = zone.with_ymd_and_hms(2026, 3, 9, 0, 0, 0).unwrap();
        draft.all_day = true;
        draft.start = to.with_timezone(&Local);
        draft.end = (to + chrono::Duration::days(2)).with_timezone(&Local);
        let patch = series_patch(
            &master,
            crate::caldav::SeriesShift::between(from, to),
            &draft,
        )
        .unwrap();
        assert_eq!(patch["start"]["date"], "2026-03-02");
        assert_eq!(patch["end"]["date"], "2026-03-04");
    }

    #[test]
    fn invitees_normalize_statuses_and_drop_non_people() {
        // Deserializing real API-shaped JSON also covers the serde renames.
        let event: EventItem = serde_json::from_str(
            r#"{
                "id": "evt-1",
                "status": "confirmed",
                "attendees": [
                    {"email": "ada@example.com", "displayName": "Ada Lovelace",
                     "responseStatus": "accepted"},
                    {"email": "bob@example.com", "responseStatus": "needsAction"},
                    {"email": "carol@example.com", "responseStatus": "wat"},
                    {"email": "room-a@resource.calendar.google.com",
                     "displayName": "Room A", "resource": true,
                     "responseStatus": "accepted"},
                    {"displayName": "No Address", "responseStatus": "accepted"}
                ],
                "start": {"dateTime": "2026-07-09T10:00:00-05:00"},
                "end": {"dateTime": "2026-07-09T11:00:00-05:00"}
            }"#,
        )
        .expect("event JSON deserializes");

        let invitees = event.invitees();
        assert_eq!(invitees.len(), 3, "{invitees:?}");
        assert_eq!(invitees[0].email, "ada@example.com");
        assert_eq!(invitees[0].name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(invitees[0].status.as_deref(), Some("accepted"));
        // needsAction is Google's wording for "hasn't replied".
        assert_eq!(invitees[1].status.as_deref(), Some("pending"));
        // An unrecognized status is dropped rather than surfaced raw.
        assert_eq!(invitees[2].status, None);
    }

    #[test]
    fn events_without_an_attendees_field_have_no_invitees() {
        let event: EventItem = serde_json::from_str(
            r#"{
                "id": "evt-2",
                "status": "confirmed",
                "start": {"date": "2026-07-09"},
                "end": {"date": "2026-07-10"}
            }"#,
        )
        .expect("event JSON deserializes");
        assert!(event.invitees().is_empty());
    }

    #[test]
    fn google_event_type_filter_skips_working_location_events() {
        let event = EventItem {
            id: "evt-1".to_string(),
            summary: Some("Office".to_string()),
            location: None,
            description: None,
            status: "confirmed".to_string(),
            event_type: "workingLocation".to_string(),
            start: EventDateTime {
                date: Some("2026-07-09".to_string()),
                date_time: None,
                time_zone: None,
            },
            conference_data: None,
            attendees: Vec::new(),
            end: EventDateTime {
                date: Some("2026-07-10".to_string()),
                date_time: None,
                time_zone: None,
            },
            recurring_event_id: None,
        };

        assert!(!event.is_displayable_calendar_event());
    }

    #[test]
    fn google_event_type_filter_keeps_default_events() {
        let event = EventItem {
            id: "evt-1".to_string(),
            summary: Some("Meeting".to_string()),
            location: None,
            description: None,
            status: "confirmed".to_string(),
            event_type: "default".to_string(),
            start: EventDateTime {
                date: None,
                date_time: Some("2026-07-09T10:00:00-05:00".to_string()),
                time_zone: None,
            },
            end: EventDateTime {
                date: None,
                date_time: Some("2026-07-09T11:00:00-05:00".to_string()),
                time_zone: None,
            },
            conference_data: None,
            attendees: Vec::new(),
            recurring_event_id: None,
        };

        assert!(event.is_displayable_calendar_event());
    }

    #[test]
    fn google_patch_clears_absent_optional_fields() {
        let now = Local::now();
        let draft = crate::store::EventDraft {
            title: "Planning".to_string(),
            start: now,
            end: now + chrono::Duration::hours(1),
            all_day: false,
            location: None,
            notes: None,
            recurrence: None,
            reminder_minutes: None,
            additional_reminders: Vec::new(),
            attendees: Vec::new(),

            instance_of: None,
            original_start: None,
            cancelled: false,
        };

        let json = serde_json::to_value(GoogleEventPatch::from_draft(&draft, false)).unwrap();

        assert!(json["location"].is_null());
        assert!(json["description"].is_null());
    }

    #[test]
    fn google_patch_serializes_recurrence_as_an_rrule_array_only_when_present() {
        let now = Local::now();
        let mut draft = crate::store::EventDraft {
            title: "Standup".to_string(),
            start: now,
            end: now + chrono::Duration::hours(1),
            all_day: false,
            location: None,
            notes: None,
            recurrence: Some(crate::recurrence::Frequency::Weekly),
            reminder_minutes: None,
            additional_reminders: Vec::new(),
            attendees: Vec::new(),

            instance_of: None,
            original_start: None,
            cancelled: false,
        };

        let json = serde_json::to_value(GoogleEventPatch::from_draft(&draft, false)).unwrap();
        assert_eq!(json["recurrence"], serde_json::json!(["RRULE:FREQ=WEEKLY"]));

        // A stop date on a timed event is a UTC instant, not the stored date.
        let until =
            crate::recurrence::Frequency::from_rrule("FREQ=WEEKLY;INTERVAL=2;UNTIL=20260731")
                .unwrap();
        draft.recurrence = Some(until);
        let json = serde_json::to_value(GoogleEventPatch::from_draft(&draft, false)).unwrap();
        assert_eq!(
            json["recurrence"],
            serde_json::json!([format!(
                "RRULE:{}",
                until.to_provider_rrule(draft.all_day, &draft.start)
            )])
        );

        // A one-off event omits the field so its payload is unchanged.
        draft.recurrence = None;
        let json = serde_json::to_value(GoogleEventPatch::from_draft(&draft, false)).unwrap();
        assert!(json.get("recurrence").is_none());
    }

    #[test]
    fn google_event_datetime_uses_its_declared_timezone_without_an_offset() {
        let datetime = EventDateTime {
            date: None,
            date_time: Some("2026-07-09T09:00:00".to_string()),
            time_zone: Some("America/New_York".to_string()),
        };

        let (local, all_day) = datetime.to_local().unwrap();

        assert!(!all_day);
        assert_eq!(
            local.with_timezone(&chrono::Utc),
            chrono::Utc.with_ymd_and_hms(2026, 7, 9, 13, 0, 0).unwrap()
        );
    }

    #[test]
    fn an_rsvp_url_asks_google_to_notify_everyone() {
        let url = event_url_notifying("primary", "evt-1").unwrap();
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "sendUpdates" && value == "all"),
            "RSVP must send sendUpdates=all so the organizer is notified: {url}"
        );
    }

    #[test]
    fn projecting_a_series_patch_keeps_the_rule_and_lays_the_new_fields_over() {
        let (master, draft) = series_fixture();
        let shift = crate::caldav::SeriesShift::between(
            draft.start - chrono::Duration::hours(1),
            draft.start,
        );
        let patch = series_patch(&master, shift, &draft).unwrap();
        let projected = projected_master(&master, &patch);

        assert_eq!(projected["summary"], "Moved");
        assert_eq!(projected["start"]["dateTime"], "2026-03-01T10:00:00-05:00");
        assert_eq!(
            projected["recurrence"],
            serde_json::json!(["RRULE:FREQ=WEEKLY;COUNT=20"])
        );
    }

    #[test]
    fn exceptions_of_a_series_are_the_events_that_point_at_its_master() {
        let events = vec![
            serde_json::json!({"id": "series-1", "summary": "Standup"}),
            serde_json::json!({"id": "ex-1", "recurringEventId": "series-1", "summary": "Moved"}),
            serde_json::json!({"id": "other", "summary": "Dentist"}),
        ];

        let exceptions = exceptions_of("series-1", &events);

        assert_eq!(exceptions.len(), 1);
        assert_eq!(exceptions[0]["id"], "ex-1");
    }

    #[test]
    fn restoring_a_master_sends_a_null_for_a_location_it_did_not_have() {
        let master = serde_json::json!({
            "summary": "Standup",
            "recurrence": ["RRULE:FREQ=WEEKLY"]
        });

        let body = master_restore_body(&master);

        assert!(body["location"].is_null());
        assert_eq!(body["recurrence"], serde_json::json!(["RRULE:FREQ=WEEKLY"]));
    }

    #[test]
    fn an_imported_exception_keeps_its_identity_and_drops_the_etag() {
        let event = serde_json::json!({
            "id": "ex-1",
            "etag": "\"abc\"",
            "htmlLink": "https://calendar.google.com/event?eid=ex-1",
            "recurringEventId": "series-1",
            "originalStartTime": {"dateTime": "2026-07-08T09:00:00-04:00"},
            "summary": "Moved one"
        });

        let body = importable_event(&event, None);

        assert!(body.get("etag").is_none());
        assert!(body.get("htmlLink").is_none());
        assert_eq!(body["id"], "ex-1");
        assert_eq!(body["recurringEventId"], "series-1");
        assert_eq!(
            body["originalStartTime"]["dateTime"],
            "2026-07-08T09:00:00-04:00"
        );
    }
}
