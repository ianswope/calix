//! Moving, resizing and pasting events: the draft arithmetic behind a drag or
//! a paste, and writing the result back with undo.

use super::*;

pub(super) fn move_handler(ui: &Rc<Ui>, events: Vec<Event>) -> MoveFn {
    let ui = Rc::downgrade(ui);
    Rc::new(
        move |kind, event_id, target_date, target_time, source_day| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            if ui.history_in_flight() {
                return;
            }
            let Some(occurrence) = occurrence_for_drag(&events, event_id, source_day) else {
                return;
            };
            if subscription::is_read_only(occurrence.account_provider.as_deref()) {
                ui.toast_overlay
                    .add_toast(plain_toast(subscription::READ_ONLY));
                return;
            }
            let Some(draft) = drag_draft(&occurrence, kind, target_date, target_time) else {
                ui.toast_overlay
                    .add_toast(plain_toast("Resize needs a timed slot in week or day view"));
                return;
            };
            // Dropped where it was picked up: nothing to write, nothing to
            // push to the provider, nothing to undo.
            if draft == occurrence.draft() {
                return;
            }
            // A local series is one row. The draft describes the grabbed
            // occurrence; the stored master has to move by the same delta, or
            // the series would be replanted on the day that was dragged.
            // An exception already has its own row, so it moves by itself.
            if occurrence.recurrence.is_some() {
                let master = match ui.store.event_by_id(occurrence.id) {
                    Ok(Some(master)) => master,
                    _ => {
                        ui.toast_overlay
                            .add_toast(plain_toast("Couldn't load the repeating event"));
                        return;
                    }
                };
                let shifted = store::shift_series(&master, &occurrence, &draft);
                confirm_series_drag(&ui, occurrence, master, draft, shifted);
                return;
            }
            apply_drag(&ui, occurrence, draft);
        },
    )
}

/// Asks whether a drag of one date changes that date or the whole series.
fn confirm_series_drag(
    ui: &Rc<Ui>,
    occurrence: Event,
    master: Event,
    this_event: EventDraft,
    all_events: EventDraft,
) {
    let alert = adw::AlertDialog::builder()
        .heading("Change repeating event?")
        .body("This event repeats. You can change only this one, or every event in the series.")
        .build();
    alert.add_response("cancel", "Cancel");
    alert.add_response("one", "Only This Event");
    alert.add_response("all", "All Events");
    alert.set_default_response(Some("cancel"));
    alert.set_close_response("cancel");
    let ui_for_dialog = ui.clone();
    alert.connect_response(None, move |_, response| match response {
        "one" => apply_occurrence_drag(&ui_for_dialog, occurrence.clone(), this_event.clone()),
        "all" => apply_drag(&ui_for_dialog, master.clone(), all_events.clone()),
        _ => {}
    });
    alert.present(Some(&ui.carousel));
}

/// Stores the dragged occurrence as an exception and records the undo entry
/// that puts this date back.
fn apply_occurrence_drag(ui: &Rc<Ui>, occurrence: Event, draft: EventDraft) {
    let (Some(master_id), Some(original)) = (occurrence.instance_of, occurrence.original_start)
    else {
        ui.toast_overlay
            .add_toast(plain_toast("Couldn't tell which occurrence this is"));
        return;
    };
    match ui.store.save_occurrence(master_id, original, &draft) {
        Ok(saved) => {
            ui.record(undo::Record::Event(undo::recorded_occurrence(
                occurrence.calendar_id,
                &saved,
            )));
            ui.reset_keeping_scroll();
        }
        Err(error) => {
            ui.toast_overlay
                .add_toast(plain_toast(&format!("Couldn't move event: {error}")));
        }
    }
}

fn apply_drag(ui: &Rc<Ui>, event: Event, draft: EventDraft) {
    let original = event.draft();
    match remote_event_handler(ui, &event) {
        Some(event_dialog::RemoteEvent::Unavailable(error)) => {
            ui.toast_overlay.add_toast(plain_toast(&error));
        }
        Some(remote_event) => {
            if let Err(error) = ui.store.update_event(event.id, &draft) {
                ui.toast_overlay.add_toast(plain_toast(&format!(
                    "Couldn't move event locally: {error}"
                )));
                return;
            }
            let _ = ui.store.mark_local_edit(event.id);
            ui.reset_keeping_scroll();

            let (tx, rx) = mpsc::channel();
            let remote_draft = draft.clone();
            std::thread::spawn(move || {
                let _ = tx.send(remote_event.update(&remote_draft));
            });
            glib::timeout_add_local(
                Duration::from_millis(100),
                clone!(
                    #[strong]
                    ui,
                    move || match rx.try_recv() {
                        Ok(Ok(())) => {
                            let _ = ui.store.clear_local_edit(event.id);
                            ui.record(undo::Record::Event(undo::Change::edited(
                                event.calendar_id,
                                event.id,
                                original.clone(),
                                draft.clone(),
                            )));
                            glib::ControlFlow::Break
                        }
                        Ok(Err(error)) => {
                            undo_failed_drag(&ui, event.id, &draft, &original);
                            ui.toast_overlay
                                .add_toast(plain_toast(&format!("Couldn't move event: {error}")));
                            glib::ControlFlow::Break
                        }
                        Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            undo_failed_drag(&ui, event.id, &draft, &original);
                            ui.toast_overlay
                                .add_toast(plain_toast("Event move stopped unexpectedly"));
                            glib::ControlFlow::Break
                        }
                    }
                ),
            );
        }
        None => {
            if let Err(error) = ui.store.update_event(event.id, &draft) {
                ui.toast_overlay
                    .add_toast(plain_toast(&format!("Couldn't move event: {error}")));
            } else {
                ui.record(undo::Record::Event(undo::Change::edited(
                    event.calendar_id,
                    event.id,
                    original,
                    draft,
                )));
                ui.reset_keeping_scroll();
            }
        }
    }
}

/// Puts back the local write a failed drag made, unless the event has changed
/// since — see [`undo_drag`].
fn undo_failed_drag(ui: &Rc<Ui>, event_id: i64, optimistic: &EventDraft, original: &EventDraft) {
    let Ok(Some(current)) = ui.store.event_by_id(event_id) else {
        return;
    };
    let Some(undo) = undo_drag(&current, optimistic, original) else {
        return;
    };
    if ui.store.update_event(event_id, &undo).is_ok() {
        let _ = ui.store.clear_local_edit(event_id);
        ui.reset_keeping_scroll();
    }
}

/// The write that undoes a failed drag, or `None` when the event has moved on.
///
/// A drag writes its new time to SQLite immediately and only learns the remote
/// move failed later, by which point the user may have dragged the same event
/// again. Undoing then would restore the state from before *both* moves and
/// throw away the newer one — which, being remote, has already succeeded. So
/// the undo only applies while the row still holds what this drag wrote, and
/// it puts back just the times: anything else edited since belongs to whoever
/// edited it.
fn undo_drag(
    current: &Event,
    optimistic: &EventDraft,
    original: &EventDraft,
) -> Option<EventDraft> {
    let unchanged = current.start == optimistic.start
        && current.end == optimistic.end
        && current.all_day == optimistic.all_day;
    if !unchanged {
        return None;
    }
    Some(EventDraft {
        start: original.start,
        end: original.end,
        all_day: original.all_day,
        ..current.draft()
    })
}

fn drag_draft(
    event: &Event,
    kind: DragKind,
    target_date: NaiveDate,
    target_time: Option<NaiveTime>,
) -> Option<EventDraft> {
    match kind {
        DragKind::Move => Some(moved_draft(event, target_date, target_time)),
        DragKind::ResizeStart => resized_start_draft(event, target_date, target_time),
        DragKind::ResizeEnd => resized_end_draft(event, target_date, target_time),
        DragKind::ToAllDay => Some(all_day_draft(event, target_date)),
    }
}

/// The occurrence a drag grabbed. Several blocks of a series share one id;
/// the source day is what tells them apart. Without one, the first copy is
/// the only candidate.
fn occurrence_for_drag(
    events: &[Event],
    event_id: i64,
    source_day: Option<NaiveDate>,
) -> Option<Event> {
    if let Some(day) = source_day
        && let Some(event) = events
            .iter()
            .find(|event| event.id == event_id && event.start.date_naive() == day)
    {
        return Some(event.clone());
    }
    events.iter().find(|event| event.id == event_id).cloned()
}

fn days_as_i32(days: i64) -> i32 {
    i32::try_from(days).unwrap_or(if days.is_negative() {
        i32::MIN
    } else {
        i32::MAX
    })
}

/// Calendar days a timed or all-day span covers. An end at midnight is
/// exclusive, matching how all-day events are stored.
fn covered_day_count(event: &Event) -> i64 {
    let last = last_covered_day(event.start, event.end);
    (last - event.start.date_naive()).num_days().max(0) + 1
}

/// The all-day event a timed block becomes, anchored on `target_date` and
/// covering the same number of calendar days.
fn all_day_draft(event: &Event, target_date: NaiveDate) -> EventDraft {
    let span = days_as_i32(covered_day_count(event)).max(1);
    EventDraft {
        start: local_day_start(target_date),
        end: local_day_start(shift_days(target_date, span)),
        all_day: true,
        ..event.draft()
    }
}

fn moved_draft(
    event: &Event,
    target_date: NaiveDate,
    target_time: Option<NaiveTime>,
) -> EventDraft {
    // Dropping an all-day chip on a timed slot gives it a time. A multi-day
    // span collapses to one hour: an all-day chip has no clock duration to keep.
    if event.all_day
        && let Some(time) = target_time
    {
        let start = resolve_forward(&Local, target_date.and_time(time));
        return EventDraft {
            start,
            end: start + ChronoDuration::hours(1),
            all_day: false,
            ..event.draft()
        };
    }
    // A slot the clocks skip or repeat is still a slot: resolved forward, as
    // everywhere else, rather than refused and the event left where it was.
    let start = resolve_forward(
        &Local,
        target_date.and_time(target_time.unwrap_or_else(|| event.start.time())),
    );
    // An all-day span is a count of calendar days, not elapsed hours: a DST
    // transition inside the original span would otherwise pull the moved end
    // off midnight and corrupt the exclusive end date.
    let end = if event.all_day {
        let span_days = (event.end.date_naive() - event.start.date_naive())
            .num_days()
            .max(1);
        local_day_start(start.date_naive() + ChronoDuration::days(span_days))
    } else {
        start + (event.end - event.start)
    };
    EventDraft {
        title: event.title.clone(),
        start,
        end,
        all_day: event.all_day,
        location: event.location.clone(),
        notes: event.notes.clone(),
        recurrence: event.recurrence,
        reminder_minutes: event.reminder_minutes,
        additional_reminders: event.additional_reminders.clone(),
        attendees: event.attendees.clone(),
        instance_of: event.instance_of,
        original_start: event.original_start,
        cancelled: event.cancelled,
    }
}

/// Where a paste goes: the slot the user clicked, or — with nothing clicked —
/// the day the view is anchored to, at the copied event's own time of day.
pub(super) fn paste_target(selected: Option<Slot>, anchored: NaiveDate) -> Slot {
    selected.unwrap_or(Slot {
        day: anchored,
        time: None,
    })
}

/// Why this event can't be cut, if it can't.
///
/// Deleting part of a series is recurrence-aware and belongs to the dialog,
/// where the "this event / all events" choice is made — a cut that guessed
/// would be exactly the second delete path the inspector deliberately doesn't
/// have. A local series shares one row across every occurrence drawn, and a
/// synced instance stands for a rule on the server.
pub(super) fn cut_refusal(event: &Event, series_instance: bool) -> Option<&'static str> {
    if event.recurrence.is_some() || event.instance_of.is_some() || series_instance {
        return Some("Cut isn't available for a repeating event — open it to delete the series");
    }
    None
}

/// The event a paste writes: the copied event re-anchored on the target day.
///
/// Two things are deliberately left behind. A repeat rule would have the
/// provider build a second series where the user asked for one event, and the
/// guest list would turn a copy into an invitation nobody chose to send.
pub(super) fn pasted_draft(
    event: &Event,
    target_date: NaiveDate,
    target_time: Option<NaiveTime>,
) -> EventDraft {
    // An all-day event has no time of day to place, so the slot a right-click
    // landed on says nothing about where its copy belongs.
    let target_time = (!event.all_day).then_some(target_time).flatten();
    EventDraft {
        recurrence: None,
        attendees: Vec::new(),
        instance_of: None,
        original_start: None,
        cancelled: false,
        ..moved_draft(event, target_date, target_time)
    }
}

fn resized_start_draft(
    event: &Event,
    target_date: NaiveDate,
    target_time: Option<NaiveTime>,
) -> Option<EventDraft> {
    if event.all_day {
        return None;
    }
    let target_time = target_time?;
    let new_start = resolve_forward(&Local, target_date.and_time(target_time));
    // Matches the interactive resize's 15-minute floor (drag::MIN_BLOCK_MINUTES)
    // so a committed resize never snaps away from its preview.
    let latest_start = event.end - ChronoDuration::minutes(15);
    let start = new_start.min(latest_start);
    Some(EventDraft {
        title: event.title.clone(),
        start,
        end: event.end,
        all_day: event.all_day,
        location: event.location.clone(),
        notes: event.notes.clone(),
        recurrence: event.recurrence,
        reminder_minutes: event.reminder_minutes,
        additional_reminders: event.additional_reminders.clone(),
        attendees: event.attendees.clone(),
        instance_of: event.instance_of,
        original_start: event.original_start,
        cancelled: event.cancelled,
    })
}

fn resized_end_draft(
    event: &Event,
    target_date: NaiveDate,
    target_time: Option<NaiveTime>,
) -> Option<EventDraft> {
    if event.all_day {
        return None;
    }
    let target_time = target_time?;
    let new_end = resolve_forward(&Local, target_date.and_time(target_time));
    let earliest_end = event.start + ChronoDuration::minutes(15);
    let end = new_end.max(earliest_end);
    Some(EventDraft {
        title: event.title.clone(),
        start: event.start,
        end,
        all_day: event.all_day,
        location: event.location.clone(),
        notes: event.notes.clone(),
        recurrence: event.recurrence,
        reminder_minutes: event.reminder_minutes,
        additional_reminders: event.additional_reminders.clone(),
        attendees: event.attendees.clone(),
        instance_of: event.instance_of,
        original_start: event.original_start,
        cancelled: event.cancelled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::test_support::*;
    use chrono::TimeZone;

    #[test]
    fn a_paste_goes_to_the_selected_slot_and_falls_back_to_the_anchored_day() {
        let anchored = NaiveDate::from_ymd_opt(2026, 7, 6).unwrap();
        let clicked = NaiveDate::from_ymd_opt(2026, 7, 9).unwrap();
        let nine = NaiveTime::from_hms_opt(9, 0, 0).unwrap();

        // A slot clicked in week or day view names an hour, and the paste
        // lands on it — that highlighted cell is what the user is looking at.
        assert_eq!(
            paste_target(
                Some(Slot {
                    day: clicked,
                    time: Some(nine)
                }),
                anchored
            ),
            Slot {
                day: clicked,
                time: Some(nine)
            }
        );

        // A month cell names a day and nothing finer, so the copy keeps its
        // own time of day — see `pasted_draft`.
        assert_eq!(
            paste_target(
                Some(Slot {
                    day: clicked,
                    time: None
                }),
                anchored
            ),
            Slot {
                day: clicked,
                time: None
            }
        );

        // Nothing clicked yet: the day the view is anchored to, at the copy's
        // own time, which is what the toast then names.
        assert_eq!(
            paste_target(None, anchored),
            Slot {
                day: anchored,
                time: None
            }
        );
    }

    #[test]
    fn cutting_a_repeating_event_is_refused_rather_than_half_done() {
        // Deleting a series is recurrence-aware and lives in the dialog; a cut
        // that quietly took one occurrence (or the whole series) would be the
        // second delete path the popover deliberately doesn't have.
        let mut event = test_event(local_at(2026, 7, 6, 9), local_at(2026, 7, 6, 10), false);
        assert_eq!(cut_refusal(&event, false), None);

        event.recurrence = Some(crate::recurrence::Frequency::Weekly);
        assert!(cut_refusal(&event, false).is_some());

        event.recurrence = None;
        assert!(
            cut_refusal(&event, true).is_some(),
            "an occurrence of a synced series is a series operation too"
        );
    }

    #[test]
    fn a_moved_occurrence_of_a_local_series_cannot_be_cut() {
        // Deleting an exception row puts the occurrence back on its original
        // slot — the opposite of a cut. The dialog writes a tombstone instead.
        let mut exception = test_event(local_at(2026, 7, 9, 9), local_at(2026, 7, 9, 10), false);
        exception.instance_of = Some(7);

        assert!(cut_refusal(&exception, false).is_some());
    }

    /// A half-hour slot this machine's clock skips in 2026, if its zone has
    /// one. Zones without daylight saving have none, and the tests that need
    /// one have nothing to check there.
    fn skipped_local_slot() -> Option<(NaiveDate, NaiveTime)> {
        let mut day = NaiveDate::from_ymd_opt(2026, 1, 1)?;
        while chrono::Datelike::year(&day) == 2026 {
            for half_hour in 0..48 {
                let time = NaiveTime::from_hms_opt(half_hour / 2, (half_hour % 2) * 30, 0)?;
                if matches!(
                    Local.from_local_datetime(&day.and_time(time)),
                    chrono::LocalResult::None
                ) {
                    return Some((day, time));
                }
            }
            day = day.succ_opt()?;
        }
        None
    }

    #[test]
    fn a_drop_or_resize_onto_a_time_the_clocks_skip_still_lands() {
        let Some((day, time)) = skipped_local_slot() else {
            return;
        };
        let event = test_event(local_at(2026, 7, 9, 9), local_at(2026, 7, 9, 10), false);

        let moved = moved_draft(&event, day, Some(time));
        assert_eq!(
            moved.start.date_naive(),
            day,
            "the event stayed where it was"
        );
        assert_eq!(moved.end - moved.start, ChronoDuration::hours(1));

        let noon = resolve_forward(&Local, day.and_hms_opt(12, 0, 0).unwrap());
        let later = test_event(noon, noon + ChronoDuration::hours(1), false);
        assert!(resized_start_draft(&later, day, Some(time)).is_some());
        let dawn = resolve_forward(&Local, day.and_hms_opt(0, 0, 0).unwrap());
        let earlier = test_event(dawn, dawn + ChronoDuration::minutes(30), false);
        assert!(resized_end_draft(&earlier, day, Some(time)).is_some());
    }

    /// A drag from 09:00 to 11:00, with the row as it stands afterwards.
    fn drag_fixture() -> (EventDraft, EventDraft, Event) {
        let original = test_event(local_at(2026, 7, 9, 9), local_at(2026, 7, 9, 10), false).draft();
        let optimistic =
            test_event(local_at(2026, 7, 9, 11), local_at(2026, 7, 9, 12), false).draft();
        let current = test_event(local_at(2026, 7, 9, 11), local_at(2026, 7, 9, 12), false);
        (original, optimistic, current)
    }

    #[test]
    fn a_failed_drag_undoes_the_move_it_wrote() {
        let (original, optimistic, current) = drag_fixture();

        let undo = undo_drag(&current, &optimistic, &original)
            .expect("the row is still what this drag wrote, so it must be put back");

        assert_eq!(undo.start, original.start);
        assert_eq!(undo.end, original.end);
    }

    #[test]
    fn a_failed_drag_leaves_a_newer_move_alone() {
        // The user dragged the same event again and that move stuck. This
        // drag's stale failure must not restore the state from before both.
        let (original, optimistic, _) = drag_fixture();
        let newer = test_event(local_at(2026, 7, 9, 15), local_at(2026, 7, 9, 16), false);

        assert!(undo_drag(&newer, &optimistic, &original).is_none());
    }

    #[test]
    fn undoing_a_drag_keeps_edits_made_to_the_rest_of_the_event() {
        // Only the times are this drag's to put back; a title typed in the
        // meantime belongs to whoever typed it.
        let (original, optimistic, mut current) = drag_fixture();
        current.title = "Renamed".to_string();

        let undo = undo_drag(&current, &optimistic, &original).expect("the times are untouched");

        assert_eq!(undo.title, "Renamed");
        assert_eq!(undo.start, original.start);
    }

    #[test]
    fn moved_all_day_draft_keeps_its_calendar_day_span() {
        // March 7–9, 2026 spans the US spring-forward transition, so in a DST
        // timezone the elapsed duration is not a whole number of days.
        let event = test_event(local_midnight(2026, 3, 7), local_midnight(2026, 3, 9), true);

        let target = NaiveDate::from_ymd_opt(2026, 3, 16).unwrap();
        let draft = moved_draft(&event, target, None);

        assert_eq!(draft.start.date_naive(), target);
        assert_eq!(draft.start.time(), NaiveTime::MIN);
        assert_eq!(
            draft.end.date_naive(),
            NaiveDate::from_ymd_opt(2026, 3, 18).unwrap()
        );
        assert_eq!(draft.end.time(), NaiveTime::MIN);
    }

    #[test]
    fn a_pasted_event_keeps_its_time_of_day_when_the_target_names_only_a_date() {
        // A month cell names a day and nothing more: the copy belongs at the
        // hour the original sat at, not at whatever time the cell invents for
        // a brand-new event.
        let event = test_event(local_at(2026, 7, 6, 9), local_at(2026, 7, 6, 10), false);

        let target = NaiveDate::from_ymd_opt(2026, 7, 9).unwrap();
        let draft = pasted_draft(&event, target, None);

        assert_eq!(draft.start.date_naive(), target);
        assert_eq!(draft.start.time(), event.start.time());
        assert_eq!(draft.end - draft.start, event.end - event.start);
        assert_eq!(draft.title, event.title);
    }

    #[test]
    fn a_pasted_event_lands_on_the_slot_the_target_names() {
        let event = test_event(local_at(2026, 7, 6, 9), local_at(2026, 7, 6, 10), false);

        let target = NaiveDate::from_ymd_opt(2026, 7, 9).unwrap();
        let draft = pasted_draft(&event, target, NaiveTime::from_hms_opt(14, 15, 0));

        assert_eq!(draft.start.date_naive(), target);
        assert_eq!(
            draft.start.time(),
            NaiveTime::from_hms_opt(14, 15, 0).unwrap()
        );
        assert_eq!(draft.end - draft.start, ChronoDuration::hours(1));
    }

    #[test]
    fn a_pasted_all_day_event_keeps_its_calendar_day_span() {
        // Same trap as the drag path: March 7-9 crosses spring forward, so a
        // span measured in elapsed hours would land the copy's end off
        // midnight and corrupt the exclusive end date.
        let event = test_event(local_midnight(2026, 3, 7), local_midnight(2026, 3, 9), true);

        let target = NaiveDate::from_ymd_opt(2026, 3, 16).unwrap();
        let draft = pasted_draft(
            &event,
            target,
            Some(NaiveTime::from_hms_opt(14, 0, 0).unwrap()),
        );

        // An all-day copy ignores the clicked time: it has no time of day.
        assert_eq!(draft.start.time(), NaiveTime::MIN);
        assert_eq!(draft.start.date_naive(), target);
        assert_eq!(
            draft.end.date_naive(),
            NaiveDate::from_ymd_opt(2026, 3, 18).unwrap()
        );
        assert_eq!(draft.end.time(), NaiveTime::MIN);
    }

    #[test]
    fn pasting_leaves_the_repeat_rule_and_the_guest_list_behind() {
        // A paste creates one ordinary event. Carrying the rule over would
        // build a second series on the provider, and carrying the attendees
        // over would mail an invitation nobody asked to send.
        let mut event = test_event(local_at(2026, 7, 6, 9), local_at(2026, 7, 6, 10), false);
        event.recurrence = Some(crate::recurrence::Frequency::Weekly);
        event.attendees = vec![store::Attendee {
            email: "friend@example.com".to_string(),
            name: None,
            status: None,
            is_self: false,
        }];
        event.location = Some("Room 5".to_string());
        event.notes = Some("Bring the deck".to_string());
        event.reminder_minutes = Some(10);

        let draft = pasted_draft(&event, NaiveDate::from_ymd_opt(2026, 7, 9).unwrap(), None);

        assert_eq!(draft.recurrence, None);
        assert!(draft.attendees.is_empty());
        // Everything that describes the event itself does come along.
        assert_eq!(draft.location.as_deref(), Some("Room 5"));
        assert_eq!(draft.notes.as_deref(), Some("Bring the deck"));
        assert_eq!(draft.reminder_minutes, Some(10));
    }

    #[test]
    fn moving_or_resizing_a_stored_exception_keeps_which_date_it_replaces() {
        let mut event = test_event(local_at(2026, 7, 16, 9), local_at(2026, 7, 16, 10), false);
        event.instance_of = Some(4);
        event.original_start = Some(local_at(2026, 7, 16, 9));
        let target = NaiveDate::from_ymd_opt(2026, 7, 17).unwrap();
        let time = NaiveTime::from_hms_opt(11, 0, 0);

        let moved = moved_draft(&event, target, time);
        let resized = resized_end_draft(&event, target, time).expect("a timed resize");

        assert_eq!(moved.instance_of, Some(4));
        assert_eq!(moved.original_start, event.original_start);
        assert!(!moved.cancelled);
        assert_eq!(resized.instance_of, Some(4));
        assert_eq!(resized.original_start, event.original_start);
    }

    #[test]
    fn pasting_an_occurrence_starts_an_ordinary_event() {
        let mut event = test_event(local_at(2026, 7, 16, 9), local_at(2026, 7, 16, 10), false);
        event.instance_of = Some(4);
        event.original_start = Some(event.start);
        event.cancelled = true;

        let draft = pasted_draft(&event, NaiveDate::from_ymd_opt(2026, 7, 23).unwrap(), None);

        assert_eq!(draft.instance_of, None);
        assert_eq!(draft.original_start, None);
        assert!(!draft.cancelled);
    }

    #[test]
    fn dropping_an_all_day_event_on_a_time_makes_it_a_one_hour_event() {
        let event = test_event(
            local_midnight(2026, 10, 21),
            local_midnight(2026, 10, 22),
            true,
        );
        let target = NaiveDate::from_ymd_opt(2026, 10, 23).unwrap();

        let draft = moved_draft(&event, target, NaiveTime::from_hms_opt(15, 30, 0));

        assert!(!draft.all_day);
        assert_eq!(draft.start.date_naive(), target);
        assert_eq!(
            draft.start.time(),
            NaiveTime::from_hms_opt(15, 30, 0).unwrap()
        );
        assert_eq!(draft.end - draft.start, ChronoDuration::hours(1));
    }

    #[test]
    fn dragging_a_timed_event_above_the_day_makes_those_days_all_day() {
        // 9pm through 1am covers two calendar days. Becoming all-day keeps
        // both, with the exclusive end on the morning after the last one.
        let event = test_event(local_at(2026, 10, 21, 21), local_at(2026, 10, 22, 1), false);

        let draft = drag_draft(
            &event,
            DragKind::ToAllDay,
            NaiveDate::from_ymd_opt(2026, 10, 21).unwrap(),
            None,
        )
        .expect("an all-day conversion");

        assert!(draft.all_day);
        assert_eq!(
            draft.start.date_naive(),
            NaiveDate::from_ymd_opt(2026, 10, 21).unwrap()
        );
        assert_eq!(draft.start.time(), NaiveTime::MIN);
        assert_eq!(
            draft.end.date_naive(),
            NaiveDate::from_ymd_opt(2026, 10, 23).unwrap()
        );
        assert_eq!(draft.end.time(), NaiveTime::MIN);
    }

    #[test]
    fn a_same_day_timed_event_becomes_one_all_day() {
        let event = test_event(local_at(2026, 10, 21, 9), local_at(2026, 10, 21, 10), false);

        let draft = drag_draft(
            &event,
            DragKind::ToAllDay,
            NaiveDate::from_ymd_opt(2026, 10, 22).unwrap(),
            None,
        )
        .expect("an all-day conversion");

        assert_eq!(
            draft.start.date_naive(),
            NaiveDate::from_ymd_opt(2026, 10, 22).unwrap()
        );
        assert_eq!(
            draft.end.date_naive(),
            NaiveDate::from_ymd_opt(2026, 10, 23).unwrap()
        );
    }

    #[test]
    fn moving_a_later_occurrence_shifts_the_whole_series() {
        // The master is Monday the 5th. The dragged block is the occurrence
        // two weeks later. Writing that block's new time onto the row would
        // plant the series on the 20th; the series has to slide by the same
        // day and the same clock change instead.
        let mut master = test_event(local_at(2026, 10, 5, 9), local_at(2026, 10, 5, 10), false);
        master.recurrence = Some(crate::recurrence::Frequency::Weekly);
        let mut occurrence = master.clone();
        occurrence.start = local_at(2026, 10, 19, 9);
        occurrence.end = local_at(2026, 10, 19, 10);
        let edited = moved_draft(
            &occurrence,
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            NaiveTime::from_hms_opt(11, 0, 0),
        );

        let shifted = store::shift_series(&master, &occurrence, &edited);

        assert_eq!(shifted.start, local_at(2026, 10, 6, 11));
        assert_eq!(shifted.end, local_at(2026, 10, 6, 12));
        assert_eq!(
            shifted.recurrence,
            Some(crate::recurrence::Frequency::Weekly)
        );
        assert_eq!(shifted.title, master.title);
    }

    #[test]
    fn resizing_one_occurrence_changes_the_series_duration() {
        let mut master = test_event(local_at(2026, 10, 5, 9), local_at(2026, 10, 5, 10), false);
        master.recurrence = Some(crate::recurrence::Frequency::Weekly);
        let mut occurrence = master.clone();
        occurrence.start = local_at(2026, 10, 19, 9);
        occurrence.end = local_at(2026, 10, 19, 10);
        let edited = resized_end_draft(
            &occurrence,
            NaiveDate::from_ymd_opt(2026, 10, 19).unwrap(),
            NaiveTime::from_hms_opt(11, 0, 0),
        )
        .expect("a timed resize");

        let shifted = store::shift_series(&master, &occurrence, &edited);

        assert_eq!(shifted.start, master.start);
        assert_eq!(shifted.end, local_at(2026, 10, 5, 11));
        assert_eq!(shifted.recurrence, master.recurrence);
    }

    #[test]
    fn the_dragged_occurrence_is_the_one_on_the_source_day() {
        let mut earlier = test_event(local_at(2026, 10, 19, 9), local_at(2026, 10, 19, 10), false);
        earlier.recurrence = Some(crate::recurrence::Frequency::Daily);
        let mut later = earlier.clone();
        later.start = local_at(2026, 10, 21, 9);
        later.end = local_at(2026, 10, 21, 10);

        let found = occurrence_for_drag(
            &[earlier.clone(), later.clone()],
            earlier.id,
            Some(NaiveDate::from_ymd_opt(2026, 10, 21).unwrap()),
        )
        .expect("the Wednesday occurrence");

        assert_eq!(found.start, later.start);
    }

    #[test]
    fn a_series_shift_applies_the_calendar_day_before_the_clock_change() {
        // 11pm dragged to 1am the next day is one day forward and 22 hours
        // back. Counting the midnight wrap a second time would land at 1am
        // the day after that.
        let mut master = test_event(local_at(2026, 10, 5, 23), local_at(2026, 10, 6, 0), false);
        master.recurrence = Some(crate::recurrence::Frequency::Daily);
        let mut occurrence = master.clone();
        occurrence.start = local_at(2026, 10, 19, 23);
        occurrence.end = local_at(2026, 10, 20, 0);
        let edited = moved_draft(
            &occurrence,
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            NaiveTime::from_hms_opt(1, 0, 0),
        );

        let shifted = store::shift_series(&master, &occurrence, &edited);

        assert_eq!(shifted.start, local_at(2026, 10, 6, 1));
        assert_eq!(shifted.end - shifted.start, ChronoDuration::hours(1));
    }

    #[test]
    fn an_all_day_series_dropped_on_a_time_starts_that_series_then() {
        let mut master = test_event(
            local_midnight(2026, 10, 5),
            local_midnight(2026, 10, 6),
            true,
        );
        master.recurrence = Some(crate::recurrence::Frequency::Weekly);
        let mut occurrence = master.clone();
        occurrence.start = local_midnight(2026, 10, 19);
        occurrence.end = local_midnight(2026, 10, 20);
        let edited = moved_draft(
            &occurrence,
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            NaiveTime::from_hms_opt(15, 30, 0),
        );

        let shifted = store::shift_series(&master, &occurrence, &edited);

        assert!(!shifted.all_day);
        assert_eq!(
            shifted.start,
            local_at(2026, 10, 6, 15) + ChronoDuration::minutes(30)
        );
        assert_eq!(shifted.end - shifted.start, ChronoDuration::hours(1));
        assert_eq!(shifted.recurrence, master.recurrence);
    }

    #[test]
    fn a_timed_series_dragged_above_the_hours_becomes_all_day() {
        let mut master = test_event(local_at(2026, 10, 5, 21), local_at(2026, 10, 6, 1), false);
        master.recurrence = Some(crate::recurrence::Frequency::Weekly);
        let mut occurrence = master.clone();
        occurrence.start = local_at(2026, 10, 19, 21);
        occurrence.end = local_at(2026, 10, 20, 1);
        let edited = drag_draft(
            &occurrence,
            DragKind::ToAllDay,
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            None,
        )
        .expect("an all-day conversion");

        let shifted = store::shift_series(&master, &occurrence, &edited);

        assert!(shifted.all_day);
        assert_eq!(shifted.start, local_midnight(2026, 10, 6));
        assert_eq!(shifted.end, local_midnight(2026, 10, 8));
        assert_eq!(shifted.recurrence, master.recurrence);
    }

    #[test]
    fn moved_timed_draft_keeps_its_elapsed_duration() {
        let start = Local
            .with_ymd_and_hms(2026, 7, 6, 9, 30, 0)
            .single()
            .unwrap();
        let event = test_event(start, start + ChronoDuration::minutes(45), false);

        let target = NaiveDate::from_ymd_opt(2026, 7, 8).unwrap();
        let draft = moved_draft(&event, target, NaiveTime::from_hms_opt(14, 0, 0));

        assert_eq!(draft.start.date_naive(), target);
        assert_eq!(draft.end - draft.start, ChronoDuration::minutes(45));
    }
}
