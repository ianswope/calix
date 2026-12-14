use crate::autostart;
use crate::caldav;
use crate::calendar_dialog;
use crate::config::Config;
use crate::date_util::{
    day_bounds, last_covered_day, local_day_start, month_grid_bounds, month_start, resolve_forward,
    shift_days, shift_months, shift_weeks, shift_years, week_bounds, week_dates, week_start,
    year_bounds, year_start,
};
use crate::event_dialog;
use crate::event_popover;
use crate::google;
use crate::icloud;
use crate::locale;
use crate::provider::{self, Provider};
use crate::search;
use crate::store::{self, Event, EventDraft, Store};
use crate::subscription;
use crate::sync::{self, SyncOutcome};
use crate::undo;
use crate::views::{
    EventSelection, MoveFn, PageActions, PasteAction, Slot, SlotSelection, drag::DragKind,
    month_view, week_view, year_view,
};
use adw::prelude::*;
use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDate, NaiveTime, Timelike};
use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::glib::clone;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use crate::views::CreateFn;
use crate::views::EditFn;

mod account_sync;
mod accounts;
mod carousel;
mod imports;
#[cfg(test)]
pub(crate) use imports::import_button_opens_a_file_picker;
mod keys;
mod moves;
#[cfg(test)]
mod test_support;

use account_sync::*;
use accounts::*;
use carousel::*;
use keys::*;
use moves::*;
/// Work parked until a rebuild verifiably centers the carousel, run once.
type SettledFn = Rc<RefCell<Option<Box<dyn FnOnce()>>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Year,
    Month,
    Week,
    Day,
}

impl ViewMode {
    const SETTING_KEY: &'static str = "view_mode";

    fn from_setting(value: Option<String>) -> Self {
        match value.as_deref() {
            Some("day") => ViewMode::Day,
            Some("week") => ViewMode::Week,
            Some("year") => ViewMode::Year,
            _ => ViewMode::Month,
        }
    }

    fn as_setting(self) -> &'static str {
        match self {
            ViewMode::Year => "year",
            ViewMode::Month => "month",
            ViewMode::Week => "week",
            ViewMode::Day => "day",
        }
    }
}

/// Persisted key for the timed-grid zoom (the pixel height of one hour row in
/// day and week views).
const ZOOM_SETTING_KEY: &str = "hour_row_height";

/// Reads the saved zoom, clamped to the valid range, falling back to the
/// default if it's absent or unparseable.
fn load_hour_row_height(store: &Store) -> i32 {
    store
        .setting(ZOOM_SETTING_KEY)
        .ok()
        .flatten()
        .and_then(|value| value.parse::<i32>().ok())
        .map(clamp_hour_row_height)
        .unwrap_or(week_view::DEFAULT_HOUR_ROW_HEIGHT)
}

fn clamp_hour_row_height(height: i32) -> i32 {
    height.clamp(
        week_view::MIN_HOUR_ROW_HEIGHT,
        week_view::MAX_HOUR_ROW_HEIGHT,
    )
}

struct State {
    view_mode: ViewMode,
    current_date: NaiveDate,
    hour_row_height: i32,
}

impl State {
    fn period_anchor(&self) -> NaiveDate {
        match self.view_mode {
            ViewMode::Year => year_start(self.current_date),
            ViewMode::Month => month_start(self.current_date),
            ViewMode::Week => week_start(self.current_date),
            ViewMode::Day => self.current_date,
        }
    }

    fn shift(&self, delta: i32) -> NaiveDate {
        self.shift_from(self.current_date, delta)
    }

    fn shift_from(&self, date: NaiveDate, delta: i32) -> NaiveDate {
        match self.view_mode {
            ViewMode::Year => shift_years(date, delta),
            ViewMode::Month => shift_months(date, delta),
            ViewMode::Week => shift_weeks(date, delta),
            ViewMode::Day => shift_days(date, delta),
        }
    }

    fn title(&self) -> String {
        match self.view_mode {
            ViewMode::Year => self.period_anchor().format("%Y").to_string(),
            ViewMode::Month => locale::month_title(self.period_anchor()),
            ViewMode::Week => {
                let days = week_dates(self.current_date);
                locale::week_title(days[0], days[6])
            }
            ViewMode::Day => locale::day_title(self.current_date),
        }
    }
}

/// Bundles the widgets `reset` and the interactive handlers both need, so
/// they don't have to be threaded through as a long parameter list.
struct Ui {
    carousel: adw::Carousel,
    calendar_list: gtk::Box,
    /// Holds the sidebar's mini month. It follows `current_date` rather than
    /// carrying an anchor of its own, so there is no second notion of "the
    /// month being looked at" that could drift from the main view's.
    mini_month: gtk::Box,
    title_label: gtk::Label,
    toast_overlay: adw::ToastOverlay,
    state: Rc<RefCell<State>>,
    store: Rc<Store>,
    config: Rc<RefCell<Config>>,
    // The calendar date the display is currently anchored to. A periodic clock
    // tick compares it against the real date so a rollover (left open
    // overnight, or crossed while the machine was suspended) can be noticed and
    // the "today" highlighting re-anchored.
    today: Rc<Cell<NaiveDate>>,
    // Which rebuild owns the carousel, and whether it has landed. Everything
    // that must not act on a half-rebuilt carousel consults this.
    sync: Rc<Cell<CarouselSync>>,
    // The period the pages currently on the carousel were built for. A quiet
    // redraw compares against it so a sync can refresh events without
    // destroying the page on screen.
    shown: Cell<Option<ShownPeriod>>,
    // A quiet redraw that arrived while a swipe was still landing. Applied
    // from `settled`, once the page on screen is safe to touch.
    pending_refresh: Cell<bool>,
    // Run once by the next rebuild that verifiably lands. Startup uses it to
    // connect the interactive handlers on the same clock that centers the
    // first page, instead of guessing at a delay.
    on_settled: SettledFn,
    // Set when a zoom updated only the visible page in place, leaving the
    // offscreen neighbor pages at the old height. Navigation then preserves
    // the hour the user was looking at across the rebuild.
    zoom_dirty: Rc<Cell<bool>>,
    // Arrow presses that arrived while a step was still animating or a rebuild
    // still landing. Applied when the carousel next settles, so a quick double
    // press moves two periods instead of losing the second — or tearing down
    // the page the first was still animating onto.
    pending_steps: Cell<i32>,
    // What account work is in flight. Owned by the `Ui` that every closure
    // already holds, so a timer can't find it gone the way it found the old
    // unparented sync buttons gone.
    activity: Rc<AccountActivity>,
    // The one visible account-refresh control. On the `Ui` because the sync
    // plumbing reports in-flight state through it, and because a widget the
    // `Ui` owns is a widget that is still alive when a callback runs.
    refresh_accounts_button: gtk::Button,
    // What the user has done and can take back, for this window's lifetime.
    // Not persisted: an undo describes a write against a row as it stood, and
    // after a restart the provider has usually moved on.
    history: Rc<RefCell<undo::History>>,
    // A remote undo is a round trip, and the change stays on the stack until it
    // lands. Without this a second Ctrl+Z during that window would try the same
    // change again and double-write it.
    history_busy: Rc<Cell<bool>>,
    // Set once a date has been asked for from outside (`calix <date>`), so the
    // first draw of a background session doesn't put it back on today.
    date_requested: Cell<bool>,
    // The header's Day toggle. A view change has to go through the toggle so
    // the header and the zoom controls follow it; the year page's day pick is
    // the one view change that starts away from the header. Empty until the
    // header is built.
    day_toggle: glib::WeakRef<gtk::ToggleButton>,
    // The event whose inspector was opened last, and the one Ctrl+C put on the
    // clipboard. Neither can live on a widget: every change rebuilds the grid,
    // so a selection marked on a chip is gone by the next redraw. The clipboard
    // holds the event as it stood when it was copied, which is also what makes
    // a paste survive the original being edited or deleted afterwards.
    selected_event: Rc<RefCell<Option<Event>>>,
    clipboard: Rc<RefCell<Option<Event>>>,
    // What the grid draws as picked: the slot a click landed on — where Ctrl+V
    // pastes — and a ring around the event Ctrl+C copies. Both hold the mark
    // itself, so a rebuilt page can put it back on the new widget.
    slots: SlotSelection,
    events: EventSelection,
}

/// Which way through the history one keypress goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryStep {
    Undo,
    Redo,
}

impl HistoryStep {
    fn nothing_to_do(self) -> &'static str {
        match self {
            Self::Undo => "Nothing to undo",
            Self::Redo => "Nothing to redo",
        }
    }

    /// What to say when the row no longer holds what the change wrote.
    fn changed_since(self) -> &'static str {
        match self {
            Self::Undo => "That event has changed since — there's nothing to take back",
            Self::Redo => "That event has changed since — that change can't be put back",
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Undo => "undo that",
            Self::Redo => "redo that",
        }
    }
}

impl Ui {
    fn toast(&self, message: &str) {
        self.toast_overlay.add_toast(plain_toast(message));
    }

    /// Takes back the last change the user made, or puts it back again.
    ///
    /// The decisions all live in [`undo`]: this reads the row as it stands,
    /// asks for the write that reverses the change, and carries it out — on the
    /// provider first when the event lives on one, because a local-only undo
    /// would be quietly reverted by the next sync.
    fn step_history(self: &Rc<Self>, step: HistoryStep) {
        if self.history_busy.get() {
            return;
        }
        self.history.borrow_mut().hold();
        let change = {
            let history = self.history.borrow();
            match step {
                HistoryStep::Undo => history.peek_undo().cloned(),
                HistoryStep::Redo => history.peek_redo().cloned(),
            }
        };
        let Some(record) = change else {
            self.toast(step.nothing_to_do());
            return;
        };
        let undo::Record::Event(change) = record else {
            self.step_series(step, record);
            return;
        };
        let current = change
            .id
            .and_then(|id| self.store.event_by_id(id).ok().flatten());
        let current_draft = current.as_ref().map(store::Event::draft);
        let write = match step {
            HistoryStep::Undo => change.undo(current_draft.as_ref()),
            HistoryStep::Redo => change.redo(current_draft.as_ref()),
        };
        let Ok(write) = write else {
            self.discard(step);
            self.toast(step.changed_since());
            return;
        };
        if undo::needs_a_remote_create(&write, self.calendar_is_local(change.calendar_id)) {
            if let undo::Write::Insert {
                calendar_id, draft, ..
            } = write
            {
                self.restore_remote_event(step, calendar_id, draft);
            }
            return;
        }
        self.apply_history_write(step, write, current);
    }

    /// Reverses a whole-series change on the provider, then lets a sync put the
    /// cached occurrences back. The local rows are the expanded series, so
    /// rewriting one of them would not undo it.
    fn step_series(self: &Rc<Self>, step: HistoryStep, record: undo::Record) {
        let undo::Record::Series(change) = record else {
            return;
        };
        self.history_busy.set(true);
        let config = self.config.borrow().google.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let outcome = match event_dialog::current_series(config.clone(), &change.locator) {
                Err(error) => SeriesStep::Failed(error),
                Ok(current) => {
                    let write = match step {
                        HistoryStep::Undo => change.undo(current.as_ref()),
                        HistoryStep::Redo => change.redo(current.as_ref()),
                    };
                    match write {
                        Err(_) => SeriesStep::Stale,
                        Ok(write) => {
                            match event_dialog::apply_series_write(config, &change.locator, &write)
                            {
                                Ok(()) => SeriesStep::Done,
                                Err(error) => SeriesStep::Failed(error),
                            }
                        }
                    }
                }
            };
            let _ = tx.send(outcome);
        });
        let ui = self.clone();
        glib::timeout_add_local(Duration::from_millis(100), move || match rx.try_recv() {
            Ok(SeriesStep::Done) => {
                ui.history_busy.set(false);
                let mut history = ui.history.borrow_mut();
                match step {
                    HistoryStep::Undo => history.commit_undo(None),
                    HistoryStep::Redo => history.commit_redo(None),
                }
                drop(history);
                ui.reset_keeping_scroll();
                ui.request_background_sync();
                glib::ControlFlow::Break
            }
            Ok(SeriesStep::Stale) => {
                ui.history_busy.set(false);
                ui.discard(step);
                ui.toast(step.changed_since());
                glib::ControlFlow::Break
            }
            Ok(SeriesStep::Failed(error)) => {
                ui.history_busy.set(false);
                ui.toast(&format!("Couldn't {}: {error}", step.verb()));
                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(mpsc::TryRecvError::Disconnected) => {
                ui.history_busy.set(false);
                ui.toast("That change stopped unexpectedly");
                glib::ControlFlow::Break
            }
        });
    }

    fn restore_remote_event(
        self: &Rc<Self>,
        step: HistoryStep,
        calendar_id: i64,
        draft: EventDraft,
    ) {
        let Some(choice) = create_targets(self)
            .into_iter()
            .find(|choice| choice.target.calendar_id() == calendar_id)
        else {
            // The calendar is gone for good, so this change can never be
            // applied. Dropped, so the ones behind it can still be reached.
            self.discard(step);
            self.toast("That event's calendar is no longer available");
            return;
        };
        if let event_dialog::CreateTarget::Unavailable { error, .. } = &choice.target {
            self.toast(error);
            return;
        }
        self.history_busy.set(true);
        let ui_for_change = self.clone();
        let ui = self.clone();
        event_dialog::create_event_async(
            self.store.clone(),
            choice.target,
            draft,
            Rc::new(move |created| {
                // Recreating a repeating event records the series. The entry
                // being finished is still the single-event delete, and it has
                // to follow the row that came back.
                let id = match &created {
                    undo::Record::Event(change) => change.id,
                    undo::Record::Series(change) => change.cached_id,
                };
                let mut history = ui_for_change.history.borrow_mut();
                match step {
                    HistoryStep::Undo => history.commit_undo(id),
                    HistoryStep::Redo => history.commit_redo(id),
                }
            }),
            move |outcome| {
                ui.history_busy.set(false);
                match outcome {
                    Ok(saved) => ui.apply_saved(saved),
                    Err((message, retryable)) => {
                        if !retryable {
                            ui.discard(step);
                            ui.request_background_sync();
                        }
                        ui.toast(&message);
                    }
                }
            },
        );
    }

    /// Whether an undo or redo is still waiting on the provider, and says so.
    ///
    /// That step writes back the whole event as it was when the step began.
    /// A drag or cut landing on the provider meanwhile would be overwritten
    /// when the step commits, locally and on the server, so those wait; the
    /// step answers in well under a second.
    fn history_in_flight(&self) -> bool {
        let busy = self.history_busy.get();
        if busy {
            self.toast("Still finishing the last undo or redo — try again in a moment");
        }
        busy
    }

    /// Drops a change that can no longer be applied, so the next keypress
    /// reaches the one behind it instead of retrying this one forever.
    fn discard(self: &Rc<Self>, step: HistoryStep) {
        let mut history = self.history.borrow_mut();
        match step {
            HistoryStep::Undo => history.discard_undo(),
            HistoryStep::Redo => history.discard_redo(),
        }
    }

    fn calendar_is_local(&self, calendar_id: i64) -> bool {
        self.store
            .local_calendars()
            .is_ok_and(|calendars| calendars.iter().any(|calendar| calendar.id == calendar_id))
    }

    /// Sends the write to the provider when there is one, then to SQLite.
    fn apply_history_write(
        self: &Rc<Self>,
        step: HistoryStep,
        write: undo::Write,
        current: Option<Event>,
    ) {
        let remote = current
            .as_ref()
            .and_then(|event| remote_event_handler(self, event));
        let remote = match remote {
            // The account is in no state to be written to. Leave the change on
            // the stack: reconnecting makes it applicable again.
            Some(event_dialog::RemoteEvent::Unavailable(error)) => {
                self.toast(&error);
                return;
            }
            Some(remote) => remote,
            None => {
                self.commit_history_write(step, &write);
                return;
            }
        };
        let call: Box<dyn FnOnce() -> Result<(), String> + Send> = match &write {
            undo::Write::Update { draft, .. } => {
                let draft = draft.clone();
                Box::new(move || remote.update(&draft))
            }
            undo::Write::Delete { .. } => Box::new(move || remote.delete()),
            // Refused before we got here — restoring onto a provider would
            // need a remote create.
            undo::Write::Insert { .. } => return,
        };
        self.history_busy.set(true);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(call());
        });
        let ui = self.clone();
        glib::timeout_add_local(Duration::from_millis(100), move || match rx.try_recv() {
            Ok(Ok(())) => {
                ui.history_busy.set(false);
                ui.commit_history_write(step, &write);
                glib::ControlFlow::Break
            }
            Ok(Err(error)) => {
                ui.history_busy.set(false);
                ui.toast(&format!("Couldn't {}: {error}", step.verb()));
                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(mpsc::TryRecvError::Disconnected) => {
                ui.history_busy.set(false);
                ui.toast("That change stopped unexpectedly");
                glib::ControlFlow::Break
            }
        });
    }

    /// Writes to SQLite and moves the change to the other stack, carrying the
    /// id the row has now — a restored row comes back with a new one.
    fn commit_history_write(self: &Rc<Self>, step: HistoryStep, write: &undo::Write) {
        match undo::apply(&self.store, write) {
            Ok(id) => {
                let mut history = self.history.borrow_mut();
                match step {
                    HistoryStep::Undo => history.commit_undo(id),
                    HistoryStep::Redo => history.commit_redo(id),
                }
                drop(history);
                self.reset_keeping_scroll();
            }
            Err(error) => self.toast(&format!("Couldn't {}: {error}", step.verb())),
        }
    }

    /// Remembers a change the user just made, so it can be taken back.
    fn record(&self, record: undo::Record) {
        let mut history = self.history.borrow_mut();
        match record {
            undo::Record::Event(change) => history.record(change),
            undo::Record::Series(change) => history.record_series(change),
        }
    }
}

/// How a series undo or redo finished. A stale series is dropped; a failure
/// stays on the stack so the next keypress can try it again.
enum SeriesStep {
    Done,
    Stale,
    Failed(String),
}

impl Ui {
    /// Redraws after the event dialog saved something, and goes back to the
    /// provider first when the local cache can't be right on its own — see
    /// [`event_dialog::Saved`].
    fn apply_saved(self: &Rc<Self>, saved: event_dialog::Saved) {
        self.reset_keeping_scroll();
        if saved == event_dialog::Saved::StaleUntilSync {
            self.request_background_sync();
        }
    }

    /// Puts the event whose inspector was opened last on the clipboard.
    fn copy_selected_event(self: &Rc<Self>) {
        if let Some(event) = self.selection("Click an event first, then Ctrl+C to copy it") {
            self.copy_event(event);
        }
    }

    /// The selected event, read back from the store. Says why when there is
    /// none: `nothing_selected` if nothing was clicked, and its own message if
    /// the event that was clicked has since been deleted.
    fn selection(self: &Rc<Self>, nothing_selected: &str) -> Option<Event> {
        let Some(snapshot) = self.selected_event.borrow().clone() else {
            self.toast(nothing_selected);
            return None;
        };
        let stored = match self.store.event_by_id(snapshot.id) {
            Ok(stored) => stored,
            Err(error) => {
                self.toast(&format!("Couldn't read that event: {error}"));
                return None;
            }
        };
        let current = current_selection(&snapshot, stored);
        if current.is_none() {
            self.clear_selection();
            self.toast("That event is no longer there");
        }
        current
    }

    fn copy_event(&self, event: Event) {
        let title = event.title.clone();
        *self.clipboard.borrow_mut() = Some(event);
        self.toast(&format!("Copied \u{201c}{title}\u{201d}"));
    }

    /// Cuts the selected event: the copy goes on the clipboard, then the event
    /// is deleted the same way the dialog deletes it.
    fn cut_selected_event(self: &Rc<Self>) {
        if self.history_in_flight() {
            return;
        }
        let Some(event) = self.selection("Click an event first, then Ctrl+X to cut it") else {
            return;
        };
        let remote = remote_event_handler(self, &event);
        if let Some(event_dialog::RemoteEvent::Unavailable(error)) = &remote {
            self.toast(error);
            return;
        }
        let series_instance = remote
            .as_ref()
            .is_some_and(event_dialog::RemoteEvent::is_series_instance);
        if let Some(refusal) = cut_refusal(&event, series_instance) {
            self.toast(refusal);
            return;
        }
        self.copy_event(event.clone());
        self.events.clear();
        *self.selected_event.borrow_mut() = None;
        let ui = self.clone();
        let ui_for_change = self.clone();
        event_dialog::delete_event_async(
            self.store.clone(),
            remote,
            event.id,
            undo::Change::deleted(event.calendar_id, event.draft()).formerly(event.id),
            Rc::new(move |change| ui_for_change.record(change)),
            // A cut takes the one event that was selected, never a series —
            // `cut_refusal` has already turned those away.
            false,
            move |outcome: Result<event_dialog::Saved, String>| match outcome {
                Ok(saved) => ui.apply_saved(saved),
                // The copy is on the clipboard either way, so a failed cut
                // leaves the event where it was rather than losing it.
                Err(message) => ui.toast(&message),
            },
        );
    }

    /// Drops both selections — the ring around an event, and the highlighted
    /// slot. The clipboard is deliberately untouched: Escape is for taking the
    /// marks off the screen, not for forgetting what was copied.
    fn clear_selection(self: &Rc<Self>) {
        self.events.clear();
        self.slots.clear();
        *self.selected_event.borrow_mut() = None;
    }

    /// Writes the clipboard's event onto `target`, keeping its time of day
    /// unless the target names one — see [`pasted_draft`].
    ///
    /// The copy goes back to the calendar it came from, so a paste never has to
    /// ask which calendar it meant. That calendar can have been disconnected or
    /// hidden since the copy, which is why the target is resolved fresh here
    /// rather than captured alongside the event.
    fn paste_event(self: &Rc<Self>, target: Slot) {
        let Some(source) = self.clipboard.borrow().clone() else {
            self.toast("Nothing to paste yet — copy an event first");
            return;
        };
        if subscription::is_read_only(source.account_provider.as_deref()) {
            self.toast(subscription::READ_ONLY);
            return;
        }
        let Some(choice) = create_targets(self)
            .into_iter()
            .find(|choice| choice.target.calendar_id() == source.calendar_id)
        else {
            self.toast("That event's calendar isn't available any more");
            return;
        };
        if let event_dialog::CreateTarget::Unavailable { error, .. } = &choice.target {
            self.toast(error);
            return;
        }
        let draft = pasted_draft(&source, target.day, target.time);
        let landed = draft.start.date_naive();
        let ui = self.clone();
        let ui_for_change = self.clone();
        event_dialog::create_event_async(
            self.store.clone(),
            choice.target,
            draft,
            Rc::new(move |change| ui_for_change.record(change)),
            move |outcome| match outcome {
                Ok(saved) => {
                    ui.apply_saved(saved);
                    ui.toast(&format!("Pasted to {}", locale::short_date(landed, false)));
                }
                Err((message, _)) => ui.toast(&message),
            },
        );
    }

    /// Asks for a quiet background sync of every connected provider.
    fn request_background_sync(self: &Rc<Self>) {
        sync_connected_accounts(self);
    }

    /// Clears the carousel and rebuilds it with prev/current/next pages
    /// centered on the selected date, landing on the usual "now" scroll spot.
    /// For going somewhere: Today, a picked date, a new day at midnight.
    /// Presses queued behind a step are dropped — they were about where the
    /// user was, not where they just asked to go.
    fn reset(self: &Rc<Self>) {
        self.pending_steps.set(0);
        self.reset_with(week_view::InitialScroll::NowOrMorning);
    }

    /// Rebuilds around the current date with the hours the user is looking at
    /// kept at the top of the grid. For everything that redraws without the
    /// user having asked to go anywhere — a sync landing, a save, an undo, a
    /// drag, a calendar toggled — and for stepping periods, where the time
    /// axis is the same and only the dates change. Landing on "now" instead
    /// yanked the view away from the evening the user had scrolled to every
    /// time a sync finished. Without a timed page on screen there is no
    /// position to keep, and the page opens where it normally would.
    ///
    /// When the pages already show this week or day, the events are swapped
    /// in place instead. A full rebuild destroys the page on screen, and that
    /// flash is what a sync looks like when nobody touched the calendar.
    fn reset_keeping_scroll(self: &Rc<Self>) {
        let (mode, date) = {
            let state = self.state.borrow();
            (state.view_mode, state.current_date)
        };
        match quiet_redraw(
            self.sync.get().is_settled(),
            self.carousel.n_pages(),
            self.shown.get(),
            mode,
            date,
        ) {
            QuietRedraw::Refresh => self.refresh_timed_pages(),
            QuietRedraw::Defer => self.pending_refresh.set(true),
            QuietRedraw::Rebuild => {
                let scroll = self
                    .visible_scroll_hours()
                    .map(week_view::InitialScroll::AtHour)
                    .unwrap_or(week_view::InitialScroll::NowOrMorning);
                self.reset_with(scroll);
            }
        }
    }

    /// `reset`, but landing the timed grid at `scroll`.
    fn reset_with(self: &Rc<Self>, scroll: week_view::InitialScroll) {
        // This rebuild is the redraw a deferred refresh was waiting to do.
        self.pending_refresh.set(false);
        let generation = {
            let mut sync = self.sync.get();
            let generation = sync.begin_rebuild();
            self.sync.set(sync);
            generation
        };
        // A full rebuild makes every page current again.
        self.zoom_dirty.set(false);

        // The mini month follows the same date, so it is rebuilt on the same
        // beat rather than left showing the month the user just navigated away
        // from.
        self.reset_mini_month();

        let mut child = self.carousel.first_child();
        while let Some(widget) = child {
            let next = widget.next_sibling();
            self.carousel.remove(&widget);
            child = next;
        }

        let state = self.state.borrow();
        let view_mode = state.view_mode;
        self.carousel.set_orientation(match view_mode {
            ViewMode::Year | ViewMode::Month => gtk::Orientation::Vertical,
            ViewMode::Week | ViewMode::Day => gtk::Orientation::Horizontal,
        });
        let current_date = state.current_date;
        let prev_date = state.shift_from(current_date, -1);
        let next_date = state.shift_from(current_date, 1);
        let title = state.title();
        drop(state);

        let current_page = self.build_page(view_mode, current_date, scroll);
        let prev_page = self.build_page(view_mode, prev_date, scroll);
        let next_page = self.build_page(view_mode, next_date, scroll);

        self.carousel.append(&prev_page);
        self.carousel.append(&current_page);
        self.carousel.append(&next_page);

        self.title_label.set_label(&title);

        // Center synchronously first. When the carousel already has geometry
        // — every rebuild after startup — this lands before GTK paints, so a
        // swipe doesn't flash the neighbor page that appending leaves at
        // position 0. It silently no-ops when width is still 0, which is what
        // the frame-clock loop below is for.
        self.carousel.scroll_to(&current_page, false);

        self.remember_shown();
        self.confirm_centered(generation, current_page);
    }

    /// Records the period the pages now on the carousel were built for.
    fn remember_shown(&self) {
        let state = self.state.borrow();
        self.shown.set(Some(ShownPeriod {
            mode: state.view_mode,
            date: state.current_date,
        }));
    }

    /// Replaces the events on the three timed pages without touching the
    /// carousel. The scroll containers stay, so the hours on screen stay and
    /// nothing is destroyed under the user's eyes.
    fn refresh_timed_pages(self: &Rc<Self>) {
        let (mode, dates, height) = {
            let state = self.state.borrow();
            let dates: Vec<NaiveDate> = [-1, 0, 1]
                .into_iter()
                .map(|delta| state.shift_from(state.current_date, delta))
                .collect();
            (state.view_mode, dates, state.hour_row_height)
        };
        let mut pages = Vec::new();
        let mut child = self.carousel.first_child();
        while let Some(page) = child {
            child = page.next_sibling();
            pages.push(page);
        }
        if pages.len() != dates.len() {
            return;
        }
        for (page, date) in pages.iter().zip(dates) {
            let days = match mode {
                ViewMode::Week => week_dates(date).to_vec(),
                ViewMode::Day => vec![date],
                ViewMode::Month | ViewMode::Year => return,
            };
            let events = page_events(&self.store, mode, date);
            let actions = self.event_callbacks(events.clone());
            week_view::replace_timed_contents(page, &days, &events, actions, height);
        }
        self.zoom_dirty.set(false);
    }

    /// Retries the scroll onto `current_page` each frame until the carousel is
    /// verifiably parked there, then marks `generation` settled.
    ///
    /// On the frame clock, never on a wall-clock delay: while the screen is
    /// blanked, the session is locked, or the machine is mid-resume, the
    /// compositor sends no frames, layout never runs, and `scroll_to` silently
    /// stays on page 0 — the previous period. A timer fires anyway and would
    /// clear the guard over a carousel sitting on the wrong page; a tick
    /// callback only runs once frames flow again.
    fn confirm_centered(self: &Rc<Self>, generation: u64, current_page: gtk::Widget) {
        // Weak: this callback lives on the carousel, which the `Ui` owns, so a
        // strong reference would be a cycle neither side ever breaks. The same
        // reasoning applies to every handler below that a `Ui`-owned widget
        // carries.
        let ui = Rc::downgrade(self);
        // Tick callbacks are `Fn`, so this loop's own progress lives in a Cell.
        let scrolled = Cell::new(false);
        self.carousel.add_tick_callback(move |carousel, _clock| {
            let Some(ui) = ui.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let frame = SettleFrame {
                owns_carousel: ui.sync.get().owns(generation),
                page_attached: current_page.parent().as_ref() == Some(carousel.upcast_ref()),
                width: carousel.width(),
                position: carousel.position(),
                scrolled: scrolled.get(),
            };
            match settle_action(frame) {
                SettleAction::Abandon => glib::ControlFlow::Break,
                SettleAction::Wait => glib::ControlFlow::Continue,
                SettleAction::Scroll => {
                    carousel.scroll_to(&current_page, false);
                    scrolled.set(true);
                    glib::ControlFlow::Continue
                }
                SettleAction::Done => {
                    ui.settled(generation);
                    glib::ControlFlow::Break
                }
            }
        });
    }

    /// Marks `generation`'s rebuild as landed and runs the work that was
    /// waiting on a carousel whose position can be trusted.
    fn settled(self: &Rc<Self>, generation: u64) {
        let mut sync = self.sync.get();
        sync.mark_settled(generation);
        self.sync.set(sync);

        if let Some(action) = self.on_settled.borrow_mut().take() {
            action();
        }
        // A date rollover noticed while this rebuild was pending was deferred
        // (tick_clock skips rollovers mid-rebuild); apply it now instead of
        // waiting out the 30s timer.
        self.tick_clock();
        self.apply_pending_steps();
        // A sync that landed mid-swipe deferred its redraw. The pages it would
        // have rebuilt are the ones now parked, so refresh them in place.
        if self.pending_refresh.take() {
            self.refresh_timed_pages();
        }
    }

    /// Takes the arrow presses that queued up while the carousel was busy and
    /// moves by them, now that its neighbours are known to be the periods they
    /// look like.
    fn apply_pending_steps(self: &Rc<Self>) {
        match pending_steps_plan(self.pending_steps.replace(0)) {
            PendingSteps::None => {}
            PendingSteps::Animate(delta) => self.step(delta),
            PendingSteps::Jump(delta) => self.navigate(delta),
        }
    }

    /// Claims the carousel for an imminent rebuild, so `page-changed` stops
    /// being trusted before any delay this navigation needs to wait out.
    fn begin_rebuild(&self) -> u64 {
        let mut sync = self.sync.get();
        let generation = sync.begin_rebuild();
        self.sync.set(sync);
        generation
    }

    /// Moves the display by `delta` periods with a full rebuild of all three
    /// pages, keeping the hours on screen. Used where there's no page worth
    /// keeping: a jump of more than one period, or a step with no settled
    /// neighbour to animate onto.
    fn navigate(self: &Rc<Self>, delta: i32) {
        let mut state = self.state.borrow_mut();
        state.current_date = state.shift(delta);
        drop(state);

        self.reset_keeping_scroll();
    }

    /// Moves one period by animating onto the neighbor page the carousel is
    /// already holding, and lets the resulting `page-changed` finish the job
    /// through `advance` — the same path a swipe takes.
    ///
    /// `navigate` is the wrong tool for a single step from a button. It
    /// rebuilds all three pages, which destroys and re-creates the page the
    /// user is looking at; `advance`'s own comment is that doing so makes the
    /// whole view flicker. There is no reason a button press should take the
    /// worse path when the page it is moving to is built and attached already.
    ///
    /// A press that lands while a step is still animating, or while a rebuild
    /// is still settling, is queued and applied once the carousel has landed —
    /// see `step_action`. It falls back to the rebuild only when there is
    /// nothing trustworthy to animate onto: more than one period, or a
    /// carousel that isn't holding the usual three pages.
    fn step(self: &Rc<Self>, delta: i32) {
        match step_action(
            delta,
            self.sync.get().is_settled(),
            self.carousel.n_pages(),
            self.carousel.position(),
        ) {
            StepAction::Animate(index) => self
                .carousel
                .scroll_to(&self.carousel.nth_page(index), true),
            StepAction::Queue => self.pending_steps.set(self.pending_steps.get() + delta),
            StepAction::Rebuild => self.navigate(delta),
        }
    }

    /// Completes a swipe: the user has already animated onto a neighbor page,
    /// so adopt it as the current one and replace only the far, offscreen page.
    ///
    /// This is why `reset_with` isn't used here. A full rebuild destroys and
    /// re-creates the page the user is looking at, in the middle of the swipe
    /// animation, and the whole view flickers. Correctness doesn't depend on
    /// having one rebuild path — it comes from `CarouselSync` and the settle
    /// loop, which this path uses exactly as `reset_with` does.
    fn advance(self: &Rc<Self>, delta: i32) {
        let generation = self.begin_rebuild();

        let mut state = self.state.borrow_mut();
        state.current_date = state.shift(delta);
        drop(state);

        // A zoom left the neighbor pages at the old hour height, so the page
        // just swiped to is stale and can't be adopted. Rebuild all three,
        // keeping the time the user was looking at; `reset_with` supersedes
        // this generation, which its own settle loop then owns.
        if self.zoom_dirty.get() {
            self.reset_keeping_scroll();
            return;
        }

        // The pages scroll together (see `link_page_scroll`), so the page just
        // landed on sits at the same hours as the one it replaced, and the new
        // far page is built to match: the next swipe reveals the same hours
        // again, not a page that happened to open at "now".
        let scroll = self
            .visible_scroll_hours()
            .map(week_view::InitialScroll::AtHour)
            .unwrap_or(week_view::InitialScroll::NowOrMorning);

        let state = self.state.borrow();
        let view_mode = state.view_mode;
        let replacement_date = state.shift_from(state.current_date, delta);
        let title = state.title();
        let hour_row_height = state.hour_row_height;
        drop(state);

        let plan = recycle_plan(delta);
        let far = if plan.drop_first {
            self.carousel.first_child()
        } else {
            self.carousel.last_child()
        };
        // Week and day keep the offscreen page and move it. Inserting a new
        // one paints that page, still full size, over the week the swipe just
        // reached, and the other week's grid shows through for a frame.
        let days = match view_mode {
            ViewMode::Week => Some(week_dates(replacement_date).to_vec()),
            ViewMode::Day => Some(vec![replacement_date]),
            ViewMode::Month | ViewMode::Year => None,
        };
        let recycled = if let (Some(far), Some(days)) = (far.clone(), days) {
            let events = page_events(&self.store, view_mode, replacement_date);
            let actions = self.event_callbacks(events.clone());
            if week_view::replace_timed_contents(&far, &days, &events, actions, hour_row_height) {
                self.carousel.reorder(&far, plan.reorder_to);
                true
            } else {
                false
            }
        } else {
            false
        };
        if !recycled {
            let replacement = self.build_page(view_mode, replacement_date, scroll);
            if let Some(far) = far {
                self.carousel.remove(&far);
            }
            if plan.insert_first {
                self.carousel.insert(&replacement, 0);
            } else {
                self.carousel.append(&replacement);
            }
        }
        self.title_label.set_label(&title);

        let Some(current_page) = self
            .carousel
            .first_child()
            .and_then(|page| page.next_sibling())
        else {
            // Nothing to center on; leave the carousel unsettled rather than
            // vouch for a page that doesn't exist, and let the next full
            // rebuild recover.
            return;
        };
        // A month or year insert leaves the new previous page at position
        // zero, and its scroll has to wait out the insert's reveal. A week
        // reorder has already flagged the carousel the same way, but the
        // allocate inside that wait clamps onto the week just left (see
        // `park_after_reorder`), so that scroll has to happen first.
        if recycled {
            park_after_reorder(&self.carousel, &current_page);
        } else {
            self.carousel.scroll_to(&current_page, false);
        }
        self.remember_shown();
        self.confirm_centered(generation, current_page);
    }

    /// Runs on a periodic timer to keep the display anchored to real time.
    /// Slides the "now" line to the current time, and when the calendar date
    /// has rolled over re-anchors "today": the highlighting always follows the
    /// real day, and if the user is still parked on today the visible page
    /// follows too. Also invoked directly on resume from suspend (see the
    /// logind listener in `build_ui`), which is what recovers a day boundary
    /// crossed while asleep — GLib's monotonic timer is frozen during suspend,
    /// so it can't be relied on to fire at wake.
    fn tick_clock(self: &Rc<Self>) {
        let now_date = Local::now().date_naive();
        let previous = self.today.get();

        // Don't disturb an in-progress swipe/rebuild; the next tick retries
        // (with `today` still unchanged, so the rollover isn't lost), and the
        // landing rebuild calls back in here as soon as it settles.
        if now_date != previous && self.sync.get().is_settled() {
            let parked_on_today = self.state.borrow().current_date == previous;
            self.today.set(now_date);
            if parked_on_today {
                self.state.borrow_mut().current_date = now_date;
                self.reset();
                return;
            }
        }

        self.refresh_now_line();
    }

    /// Slides every "now" indicator currently in the carousel to the current
    /// time of day, in place — no rebuild, so the user's scroll position and
    /// swipe are untouched.
    fn refresh_now_line(&self) {
        let hour_row_height = self.state.borrow().hour_row_height;
        let margin = week_view::now_indicator_margin_top(hour_row_height);
        let mut child = self.carousel.first_child();
        while let Some(page) = child {
            move_now_indicators(&page, margin);
            child = page.next_sibling();
        }
    }

    /// Rebuilds the sidebar's mini month from the current date.
    ///
    /// Its arrows move the main view by a month rather than paging the
    /// thumbnail alone. One date is being looked at, not two, and a mini month
    /// showing March while the grid shows August is a bug users have to hold in
    /// their head.
    fn reset_mini_month(self: &Rc<Self>) {
        let mut child = self.mini_month.first_child();
        while let Some(widget) = child {
            let next = widget.next_sibling();
            self.mini_month.remove(&widget);
            child = next;
        }

        let anchor = self.state.borrow().current_date;
        let (range_start, range_end) = month_grid_bounds(anchor);
        let events = self
            .store
            .events_between(store::day_start(range_start), store::day_start(range_end))
            .unwrap_or_default();

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let prev = gtk::Button::from_icon_name("go-previous-symbolic");
        let next = gtk::Button::from_icon_name("go-next-symbolic");
        for button in [&prev, &next] {
            button.add_css_class("flat");
        }
        let title = gtk::Label::new(Some(&locale::month_title(anchor)));
        title.add_css_class("heading");
        title.set_hexpand(true);
        title.set_xalign(0.0);
        header.append(&title);
        header.append(&prev);
        header.append(&next);

        for (button, delta) in [(&prev, -1), (&next, 1)] {
            let ui = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                let Some(ui) = ui.upgrade() else {
                    return;
                };
                let shifted = shift_months(ui.state.borrow().current_date, delta);
                ui.state.borrow_mut().current_date = shifted;
                ui.reset_keeping_scroll();
            });
        }

        let ui = Rc::downgrade(self);
        let thumbnail = year_view::month_thumbnail(
            month_start(anchor),
            &events,
            self.today.get(),
            Rc::new(move |picked: NaiveDate| {
                let Some(ui) = ui.upgrade() else {
                    return;
                };
                // Keeps the current view mode: the mini month answers "take me
                // to this date", not "show me a day".
                ui.state.borrow_mut().current_date = picked;
                ui.reset();
            }),
        );

        self.mini_month.append(&header);
        self.mini_month.append(&thumbnail);
    }

    /// Rebuilds the calendar list after accounts or calendars changed. The
    /// scrolled window around it is made once and kept, and only its content is
    /// swapped, so a sync landing doesn't throw a long list back to its top.
    fn reset_calendar_sidebar(self: &Rc<Self>) {
        let scrolled = match self
            .calendar_list
            .first_child()
            .and_then(|child| child.downcast::<gtk::ScrolledWindow>().ok())
        {
            Some(scrolled) => scrolled,
            None => {
                let scrolled = gtk::ScrolledWindow::builder()
                    .hscrollbar_policy(gtk::PolicyType::Never)
                    .hexpand(true)
                    .vexpand(true)
                    .build();
                self.calendar_list.append(&scrolled);
                scrolled
            }
        };

        // A switch flipping is the only change the list reports, and the
        // switch already shows it: only the grid needs redrawing. Rebuilding
        // the list here is what reset its scroll on every toggle.
        let ui = Rc::downgrade(self);
        let content = calendar_dialog::build_list(self.store.clone(), move || {
            let ui = ui.clone();
            glib::idle_add_local_once(move || {
                if let Some(ui) = ui.upgrade() {
                    ui.reset_keeping_scroll();
                }
            });
        });
        swap_scrolled_child(&scrolled, &content);
    }

    /// The callbacks a timed or month page is wired up with: clicking empty
    /// space opens a new-event dialog, clicking an event opens it, dragging
    /// commits a move/resize, and the right-click menu pastes what was copied.
    /// `events` is this page's event set, which the move handler needs to
    /// resolve a drag back to its event.
    fn event_callbacks(self: &Rc<Self>, events: Vec<Event>) -> PageActions {
        let on_create: CreateFn = {
            let ui = Rc::downgrade(self);
            Rc::new(
                move |start: DateTime<Local>, end: Option<DateTime<Local>>| {
                    let Some(ui) = ui.upgrade() else {
                        return;
                    };
                    let ui_for_saved = ui.clone();
                    let ui_for_change = ui.clone();
                    event_dialog::open(
                        &ui.carousel,
                        ui.store.clone(),
                        create_targets(&ui),
                        None,
                        start,
                        end,
                        move |saved| ui_for_saved.apply_saved(saved),
                        move |change| ui_for_change.record(change),
                        None,
                    );
                },
            )
        };
        // Clicking an event shows the inspector; the dialog is what its Edit
        // button opens. Glancing at when something is — by far the commoner
        // reason to click — no longer costs a modal to dismiss.
        let open_dialog: Rc<dyn Fn(Event)> = {
            let ui = Rc::downgrade(self);
            Rc::new(move |event: Event| {
                let Some(ui) = ui.upgrade() else {
                    return;
                };
                if subscription::is_read_only(event.account_provider.as_deref()) {
                    ui.toast(subscription::READ_ONLY);
                    return;
                }
                // The clicked block is the occurrence: it carries that date and
                // which series it belongs to. Replacing it with the stored
                // master would edit every week.
                let start = event.start;
                let ui_for_saved = ui.clone();
                let ui_for_change = ui.clone();
                let remote_event = remote_event_handler(&ui, &event);
                event_dialog::open(
                    &ui.carousel,
                    ui.store.clone(),
                    Vec::new(),
                    Some(event),
                    start,
                    None,
                    move |saved| ui_for_saved.apply_saved(saved),
                    move |change| ui_for_change.record(change),
                    remote_event,
                );
            })
        };
        let on_edit: EditFn = {
            let open_dialog = open_dialog.clone();
            let ui = Rc::downgrade(self);
            Rc::new(move |event: Event, anchor: gtk::Widget| {
                let Some(ui) = ui.upgrade() else {
                    return;
                };
                let remote = remote_event_handler(&ui, &event);
                let ui_for_changed = ui.clone();
                let ui_for_copy = ui.clone();
                // Clicking an event selects it: Ctrl+C and Ctrl+X then have
                // something to work on, and still do after the popover has been
                // dismissed — which is why the ring stays until Escape.
                *ui.selected_event.borrow_mut() = Some(event.clone());
                ui.events.select(event.id, &anchor);
                let copied = event.clone();
                event_popover::open(
                    &anchor,
                    &event,
                    open_dialog.clone(),
                    ui.store.clone(),
                    remote,
                    Rc::new(move || ui_for_changed.reset_keeping_scroll()),
                    Rc::new(move || ui_for_copy.copy_event(copied.clone())),
                );
            })
        };
        let on_move = move_handler(self, events);
        PageActions {
            on_create,
            on_edit,
            on_move,
            paste: self.paste_action(),
            slots: self.slots.clone(),
            events: self.events.clone(),
        }
    }

    /// The right-click menu's paste half. Both halves read the clipboard when
    /// they run, not when the page was built, so a copy made after this page
    /// was drawn is still offered.
    fn paste_action(self: &Rc<Self>) -> PasteAction {
        let ui_for_ready = Rc::downgrade(self);
        let ui_for_paste = Rc::downgrade(self);
        PasteAction {
            ready: Rc::new(move || {
                ui_for_ready
                    .upgrade()
                    .is_some_and(|ui| ui.clipboard.borrow().is_some())
            }),
            paste: Rc::new(move |slot: Slot| {
                if let Some(ui) = ui_for_paste.upgrade() {
                    ui.paste_event(slot);
                }
            }),
        }
    }

    /// Builds one page (month grid or week/day grid) for `date`, wired up to
    /// query this page's events from the store and to open the event dialog on
    /// create/edit clicks. `initial_scroll` only matters for timed views.
    fn build_page(
        self: &Rc<Self>,
        view_mode: ViewMode,
        date: NaiveDate,
        initial_scroll: week_view::InitialScroll,
    ) -> gtk::Widget {
        let events = page_events(&self.store, view_mode, date);
        let actions = self.event_callbacks(events.clone());

        let page = match view_mode {
            ViewMode::Year => {
                // Picking a day drops into Day view on it, which is the only
                // reason to click a date at this zoom.
                let ui = Rc::downgrade(self);
                year_view::build(
                    date,
                    &events,
                    Rc::new(move |picked: NaiveDate| {
                        let Some(ui) = ui.upgrade() else {
                            return;
                        };
                        ui.state.borrow_mut().current_date = picked;
                        // Through the header's toggle, so the header and the
                        // zoom controls change with the grid. Its handler
                        // sets the mode and redraws.
                        match ui.day_toggle.upgrade() {
                            Some(day_toggle) => day_toggle.set_active(true),
                            None => {
                                set_view_mode(&ui, ViewMode::Day);
                                ui.reset();
                            }
                        }
                    }),
                )
            }
            ViewMode::Month => month_view::build(date, &events, actions),
            ViewMode::Week => {
                let hour_row_height = self.state.borrow().hour_row_height;
                week_view::build(date, &events, actions, hour_row_height, initial_scroll)
            }
            ViewMode::Day => {
                let hour_row_height = self.state.borrow().hour_row_height;
                week_view::build_day(date, &events, actions, hour_row_height, initial_scroll)
            }
        };
        link_page_scroll(&page);
        page
    }

    /// The `ScrolledWindow` of the currently visible (middle) page, if it's a
    /// timed view.
    fn visible_scrolled(&self) -> Option<gtk::ScrolledWindow> {
        let page = self.carousel.first_child()?.next_sibling()?;
        timed_grid_of(&page)
    }

    /// The fractional hour currently at the top of the visible timed page,
    /// derived from its scroll offset and the current hour height.
    fn visible_scroll_hours(&self) -> Option<f64> {
        let scrolled = self.visible_scrolled()?;
        let height = self.state.borrow().hour_row_height;
        (height > 0).then(|| scrolled.vadjustment().value() / height as f64)
    }

    /// Re-renders just the visible page's hour grid at `new_height`, reusing
    /// its scroll container and keeping the same time at the top of the
    /// viewport. This is the cheap, flash-free path that a live pinch drives
    /// on every frame — no carousel surgery, no full rebuild. The offscreen
    /// neighbor pages are left stale until `refresh_neighbor_pages`.
    fn zoom_visible_page(self: &Rc<Self>, new_height: i32) {
        let (view_mode, date, old_height) = {
            let state = self.state.borrow();
            (state.view_mode, state.current_date, state.hour_row_height)
        };
        if view_mode == ViewMode::Month || new_height == old_height {
            return;
        }
        let Some(scrolled) = self.visible_scrolled() else {
            return;
        };
        let vadj = scrolled.vadjustment();
        let top_hours = if old_height > 0 {
            vadj.value() / old_height as f64
        } else {
            0.0
        };

        let (days, range) = match view_mode {
            ViewMode::Week => (week_dates(date).to_vec(), week_bounds(date)),
            _ => (vec![date], day_bounds(date)),
        };
        let events = self
            .store
            .events_between(store::day_start(range.0), store::day_start(range.1))
            .unwrap_or_default();
        let actions = self.event_callbacks(events.clone());
        let grid = week_view::build_hour_grid(&days, &events, actions, new_height);
        scrolled.set_child(Some(&grid));

        // Set the adjustment to the same time synchronously so the new grid
        // paints in place on its first frame instead of flashing at midnight
        // and then jumping (which is what an idle-deferred scroll would do).
        let upper = (24 * new_height) as f64;
        vadj.set_upper(upper.max(vadj.page_size()));
        vadj.set_value(
            (top_hours * new_height as f64).clamp(0.0, (upper - vadj.page_size()).max(0.0)),
        );

        self.state.borrow_mut().hour_row_height = new_height;
        // The neighbor pages are now stale; the next swipe will rebuild.
        self.zoom_dirty.set(true);
    }
}

thread_local! {
    /// The window that's up, so a forwarded `calix <date>` can move it.
    /// One `Ui` per process: `open` reuses this instead of building a second
    /// set of timers when the window was only hidden.
    static LIVE_UI: RefCell<Option<Rc<Ui>>> = const { RefCell::new(None) };
    /// The logind resume subscription is process-wide; a second `build`
    /// must not `mem::forget` another one.
    static LOGIND_SUBSCRIBED: Cell<bool> = const { Cell::new(false) };
    /// Set when this process started as the background alert process, so
    /// closing the window hides it rather than destroying the session.
    static BACKGROUND_SESSION: Cell<bool> = const { Cell::new(false) };
}

/// Whether this process already has a `Ui` and should reuse it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionAction {
    Reuse,
    Build,
}

fn session_action(live_exists: bool) -> SessionAction {
    if live_exists {
        SessionAction::Reuse
    } else {
        SessionAction::Build
    }
}

fn hide_window_instead_of_destroying(keep_running: bool) -> bool {
    keep_running
}

fn should_subscribe_to_logind(already_subscribed: bool) -> bool {
    !already_subscribed
}

fn session_keeps_running() -> bool {
    BACKGROUND_SESSION.with(Cell::get) || autostart::enabled()
}

/// The day a window opens on once it can first draw. A session built without
/// a date re-reads the clock, since it may have been built long before it was
/// shown — unless a date has been asked for in the meantime, which is what
/// the first `calix <date>` to a background session is.
fn startup_date(
    built_for: Option<NaiveDate>,
    asked_since: bool,
    current: NaiveDate,
    today: NaiveDate,
) -> NaiveDate {
    if built_for.is_none() && !asked_since {
        today
    } else {
        current
    }
}

/// Shows Calix on `date`, or wherever it already was when no date was asked
/// for. Every activation lands here: the first builds the window, and a second
/// `calix` invocation moves the one on screen instead of opening another.
pub fn open(app: &adw::Application, date: Option<NaiveDate>) {
    let live = LIVE_UI.with(|live| live.borrow().clone());
    match session_action(live.is_some()) {
        SessionAction::Reuse => {
            let ui = live.expect("Reuse requires a live session");
            if let Some(date) = date {
                ui.date_requested.set(true);
                ui.state.borrow_mut().current_date = date;
                ui.reset();
            }
            if let Some(window) = app.windows().into_iter().next() {
                window.present();
            }
        }
        SessionAction::Build => build(app, date, true),
    }
}

pub fn start_background(app: &adw::Application) {
    BACKGROUND_SESSION.with(|flag| flag.set(true));
    if session_action(LIVE_UI.with(|live| live.borrow().is_some())) == SessionAction::Build {
        build(app, None, false);
    }
}

fn build(app: &adw::Application, date: Option<NaiveDate>, show_window: bool) {
    // Register the keyring store on the main thread before any sync worker
    // spawns, so the concurrent launch/resync threads don't race its lazy
    // initialization. See `icloud::credentials::prime_keyring_store`.
    icloud::credentials::prime_keyring_store();

    let store = match Store::open() {
        Ok(store) => Rc::new(store),
        Err(error) => {
            show_startup_error(app, &error.to_string(), date);
            return;
        }
    };
    let initial_view_mode =
        ViewMode::from_setting(store.setting(ViewMode::SETTING_KEY).unwrap_or_default());
    let initial_hour_row_height = load_hour_row_height(&store);
    let state = Rc::new(RefCell::new(State {
        view_mode: initial_view_mode,
        current_date: date.unwrap_or_else(|| Local::now().date_naive()),
        hour_row_height: initial_hour_row_height,
    }));

    let carousel = adw::Carousel::builder()
        .allow_scroll_wheel(true)
        .hexpand(true)
        .vexpand(true)
        .build();
    let calendar_sidebar = gtk::Box::new(gtk::Orientation::Vertical, 0);
    calendar_sidebar.set_size_request(300, -1);
    calendar_sidebar.set_visible(false);
    calendar_sidebar.add_css_class("calendar-sidebar");
    let mini_month = gtk::Box::new(gtk::Orientation::Vertical, 0);
    mini_month.add_css_class("mini-month");

    let calendar_list = gtk::Box::new(gtk::Orientation::Vertical, 0);
    calendar_list.set_hexpand(true);
    calendar_list.set_vexpand(true);
    let refresh_accounts_button = gtk::Button::from_icon_name("view-refresh-symbolic");
    let title_label = gtk::Label::builder().css_classes(["title"]).build();
    title_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title_label.set_width_chars(12);
    title_label.set_max_width_chars(28);

    let ui = Rc::new(Ui {
        carousel: carousel.clone(),
        calendar_list: calendar_list.clone(),
        mini_month: mini_month.clone(),
        title_label,
        toast_overlay: adw::ToastOverlay::new(),
        state,
        store,
        config: Rc::new(RefCell::new(Config::load())),
        today: Rc::new(Cell::new(Local::now().date_naive())),
        // Starts unsettled, so nothing treats the carousel as authoritative
        // before the first rebuild has centered it.
        sync: Rc::new(Cell::new(CarouselSync::default())),
        shown: Cell::new(None),
        pending_refresh: Cell::new(false),
        on_settled: Rc::new(RefCell::new(None)),
        zoom_dirty: Rc::new(Cell::new(false)),
        pending_steps: Cell::new(0),
        activity: Rc::new(AccountActivity::default()),
        refresh_accounts_button: refresh_accounts_button.clone(),
        history: Rc::new(RefCell::new(undo::History::default())),
        history_busy: Rc::new(Cell::new(false)),
        date_requested: Cell::new(false),
        day_toggle: glib::WeakRef::new(),
        selected_event: Rc::new(RefCell::new(None)),
        clipboard: Rc::new(RefCell::new(None)),
        slots: SlotSelection::default(),
        events: EventSelection::default(),
    });

    LIVE_UI.with(|live| live.replace(Some(ui.clone())));

    // Keep the display anchored to real time: slide the "now" line and, on a
    // date rollover, re-anchor "today". A half-minute cadence keeps the line
    // reasonably fresh while the app is awake. This timer is frozen during
    // suspend (GLib's monotonic clock stops), so recovery from an overnight
    // sleep comes from the logind resume listener below, not from this tick.
    let clock_source = Cell::new(Some(glib::timeout_add_seconds_local(
        30,
        clone!(
            #[weak]
            ui,
            #[upgrade_or]
            glib::ControlFlow::Break,
            move || {
                ui.tick_clock();
                glib::ControlFlow::Continue
            }
        ),
    )));

    // Surface event alerts as desktop notifications. Each tick checks the
    // window since the previous one — contiguous half-open windows, so an
    // alert fires exactly once even when suspend/resume delays a tick (it
    // then fires late rather than silently dropping). The two-day query
    // horizon comfortably covers the longest lead time, one day.
    let notify_app = app.clone();
    sweep_due_alerts(&ui, &notify_app);
    let alert_source = Cell::new(Some(glib::timeout_add_seconds_local(
        60,
        clone!(
            #[weak]
            ui,
            #[upgrade_or]
            glib::ControlFlow::Break,
            move || {
                sweep_due_alerts(&ui, &notify_app);
                glib::ControlFlow::Continue
            }
        ),
    )));

    // Tooltips carry the accelerator: with no menu bar and no shortcuts
    // window yet, the control itself is the only place a binding can be
    // discovered.
    let today_button = gtk::Button::builder().label("Today").build();
    today_button.add_css_class("header-small");
    today_button.set_tooltip_text(Some("Jump to today (Ctrl+T)"));
    // Header-bar children default to valign fill, which stretches buttons to
    // the bar's full content height — natural (small) height needs center.
    today_button.set_valign(gtk::Align::Center);
    let prev_button = gtk::Button::from_icon_name("go-previous-symbolic");
    prev_button.set_tooltip_text(Some("Previous (Ctrl+Left)"));
    let next_button = gtk::Button::from_icon_name("go-next-symbolic");
    next_button.set_tooltip_text(Some("Next (Ctrl+Right)"));
    let nav_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    nav_box.add_css_class("linked");
    nav_box.append(&prev_button);
    nav_box.append(&next_button);

    let year_toggle = gtk::ToggleButton::builder()
        .label("Year")
        .active(initial_view_mode == ViewMode::Year)
        .build();
    let month_toggle = gtk::ToggleButton::builder()
        .label("Month")
        .group(&year_toggle)
        .active(initial_view_mode == ViewMode::Month)
        .build();
    let week_toggle = gtk::ToggleButton::builder()
        .label("Week")
        .group(&year_toggle)
        .active(initial_view_mode == ViewMode::Week)
        .build();
    let day_toggle = gtk::ToggleButton::builder()
        .label("Day")
        .group(&year_toggle)
        .active(initial_view_mode == ViewMode::Day)
        .build();
    ui.day_toggle.set(Some(&day_toggle));
    year_toggle.set_tooltip_text(Some("Year view (Ctrl+1)"));
    month_toggle.set_tooltip_text(Some("Month view (Ctrl+2)"));
    week_toggle.set_tooltip_text(Some("Week view (Ctrl+3)"));
    day_toggle.set_tooltip_text(Some("Day view (Ctrl+4)"));

    let view_toggle_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    view_toggle_box.add_css_class("linked");
    view_toggle_box.append(&year_toggle);
    view_toggle_box.append(&month_toggle);
    view_toggle_box.append(&week_toggle);
    view_toggle_box.append(&day_toggle);
    view_toggle_box.set_valign(gtk::Align::Center);
    for toggle in [&year_toggle, &month_toggle, &week_toggle, &day_toggle] {
        toggle.add_css_class("header-small");
    }

    // Stretch/compress the visible day in week and day views. Hidden in
    // month view, where there is no timed grid to zoom.
    let zoom_out_button = gtk::Button::from_icon_name("zoom-out-symbolic");
    zoom_out_button.set_tooltip_text(Some("Compress the day — fit more hours on screen"));
    let zoom_in_button = gtk::Button::from_icon_name("zoom-in-symbolic");
    zoom_in_button.set_tooltip_text(Some("Stretch the day out — show finer detail"));
    let zoom_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    zoom_box.add_css_class("linked");
    zoom_box.append(&zoom_out_button);
    zoom_box.append(&zoom_in_button);
    zoom_box.set_valign(gtk::Align::Center);
    for button in [&zoom_out_button, &zoom_in_button] {
        button.add_css_class("header-small");
    }
    refresh_zoom_controls(&ui, &zoom_box, &zoom_out_button, &zoom_in_button);

    let search_button = gtk::Button::from_icon_name("system-search-symbolic");
    search_button.set_tooltip_text(Some("Search events (Ctrl+F)"));
    search_button.connect_clicked(clone!(
        // Weak: the button lives under the window `Ui` owns, so a strong
        // capture here is a cycle that keeps the whole window alive.
        #[weak]
        ui,
        move |button| {
            let ui_for_pick = ui.clone();
            search::open(
                button,
                ui.store.clone(),
                Rc::new(move |event: Event| {
                    // Land on the event's day and let the normal render show
                    // it, rather than inventing a selection state the grid
                    // would then have to maintain.
                    ui_for_pick.state.borrow_mut().current_date = event.start.date_naive();
                    ui_for_pick.pending_steps.set(0);
                    ui_for_pick.reset_with(scroll_showing(&event));
                }),
            );
        }
    ));

    let new_event_button = gtk::Button::from_icon_name("list-add-symbolic");
    new_event_button.set_tooltip_text(Some("New Event (Ctrl+N)"));
    new_event_button.connect_clicked(clone!(
        // Weak: the button lives under the window `Ui` owns, so a strong
        // capture here is a cycle that keeps the whole window alive.
        #[weak]
        ui,
        move |_| {
            let start = next_half_hour();
            let ui2 = ui.clone();
            let ui_for_change = ui.clone();
            event_dialog::open(
                &ui.carousel,
                ui.store.clone(),
                create_targets(&ui),
                None,
                start,
                None,
                move |saved| ui2.apply_saved(saved),
                move |change| ui_for_change.record(change),
                None,
            );
        }
    ));

    // One primary action, one refresh, one way into the account list. Which
    // providers are connected is a property of the store, not of a control per
    // protocol, so nothing here is per-provider any more.
    let connect_account_button = gtk::Button::with_label("Connect an account");
    connect_account_button.add_css_class("suggested-action");
    connect_account_button.set_hexpand(true);
    connect_account_button.connect_clicked(clone!(
        // Weak: the button lives under the window `Ui` owns, so a strong
        // capture here is a cycle that keeps the whole window alive.
        #[weak]
        ui,
        move |_| open_account_chooser(&ui, false)
    ));

    update_refresh_affordance(&ui);
    connect_refresh_button(&ui);

    let manage_accounts_button = gtk::Button::builder()
        .label("Manage")
        .css_classes(["header-small", "flat"])
        .valign(gtk::Align::Center)
        .build();
    manage_accounts_button.set_tooltip_text(Some("View and remove connected accounts"));
    manage_accounts_button.connect_clicked(clone!(
        // Weak: the button lives under the window `Ui` owns, so a strong
        // capture here is a cycle that keeps the whole window alive.
        #[weak]
        ui,
        move |_| open_manage_accounts_dialog(&ui)
    ));

    calendar_sidebar.append(&sidebar_actions(
        &connect_account_button,
        &refresh_accounts_button,
        &manage_accounts_button,
    ));
    calendar_sidebar.append(&mini_month);
    calendar_sidebar.append(&calendar_list);
    ui.reset_calendar_sidebar();
    ui.reset_mini_month();

    // Refresh from every connected account as soon as the window is up, then
    // keep the grid fresh with a periodic background re-sync while the app
    // stays open. Both passes are quiet on success (errors still toast) so they
    // don't nag; `sync_connected_accounts` touches only providers that have an
    // account and aren't already mid-sync. The launch pass is deferred a beat
    // so the window paints first.
    let launch_sync = schedule_launch_sync(clone!(
        #[strong]
        ui,
        move || sync_connected_accounts(&ui)
    ));
    let periodic_sync = Cell::new(Some(glib::timeout_add_seconds_local(
        15 * 60,
        clone!(
            #[weak]
            ui,
            #[upgrade_or]
            glib::ControlFlow::Break,
            move || {
                sync_connected_accounts(&ui);
                glib::ControlFlow::Continue
            }
        ),
    )));

    // The periodic timers above run on GLib's monotonic clock, which is frozen
    // while the machine is suspended — so after an overnight sleep they don't
    // fire at wake, they only resume counting down the remainder of their
    // interval. That leaves the grid parked on yesterday and unsynced until up
    // to a full interval of use later. Recover deterministically instead:
    // logind broadcasts `PrepareForSleep(b)` — true just before sleep, false
    // right after resume — so on the resume edge re-anchor "today"/now and kick
    // a background sync. gio speaks D-Bus, so this needs no new dependency; the
    // shared system-bus connection is kept alive by gio for the process's life,
    // which keeps the subscription live.
    if should_subscribe_to_logind(LOGIND_SUBSCRIBED.with(Cell::get)) {
        LOGIND_SUBSCRIBED.with(|flag| flag.set(true));
        if let Ok(system_bus) = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) {
            let resume_app = app.clone();
            let subscription = system_bus.subscribe_to_signal(
                Some("org.freedesktop.login1"),
                Some("org.freedesktop.login1.Manager"),
                Some("PrepareForSleep"),
                Some("/org/freedesktop/login1"),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    // PrepareForSleep(b): `true` just before sleep, `false`
                    // right after resume. Only the resume edge matters; treat an
                    // unreadable payload as "going to sleep" so a malformed
                    // signal can't trigger a spurious sync.
                    if signal
                        .parameters
                        .child_value(0)
                        .get::<bool>()
                        .unwrap_or(true)
                    {
                        return;
                    }
                    let Some(ui) = LIVE_UI.with(|live| live.borrow().clone()) else {
                        return;
                    };
                    ui.tick_clock();
                    sync_connected_accounts(&ui);
                    sweep_due_alerts(&ui, &resume_app);
                },
            );
            // The subscription unsubscribes when dropped. Installed once per
            // process and leaked so a later rebuild cannot stack another.
            std::mem::forget(subscription);
        }
    }

    let calendars_button = gtk::ToggleButton::new();
    calendars_button.set_child(Some(&gtk::Image::from_icon_name(
        "x-office-calendar-symbolic",
    )));
    calendars_button.set_tooltip_text(Some("Show Calendars"));
    calendars_button.set_active(false);
    calendars_button.connect_clicked(clone!(
        #[strong]
        calendar_sidebar,
        move |button| {
            calendar_sidebar.set_visible(button.is_active());
        }
    ));

    let header = adw::HeaderBar::new();
    header.pack_start(&today_button);
    header.pack_start(&nav_box);
    header.set_title_widget(Some(&ui.title_label));
    header.pack_end(&view_toggle_box);
    header.pack_end(&zoom_box);
    header.pack_end(&new_event_button);
    header.pack_end(&search_button);
    header.pack_end(&calendars_button);
    header.pack_end(&imports::button(&ui));

    let paned = gtk::Paned::new(gtk::Orientation::Horizontal);
    paned.set_start_child(Some(&calendar_sidebar));
    paned.set_resize_start_child(false);
    paned.set_shrink_start_child(false);
    paned.set_end_child(Some(&carousel));

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&paned));

    ui.toast_overlay.set_child(Some(&toolbar_view));

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Calix")
        .default_width(1100)
        .default_height(750)
        .content(&ui.toast_overlay)
        .build();

    imports::connect_drop(&window, &ui);

    window.connect_close_request(|window| {
        if hide_window_instead_of_destroying(session_keeps_running()) {
            window.set_visible(false);
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.connect_destroy(move |_| {
        LIVE_UI.with(|live| live.replace(None));
        if let Some(id) = clock_source.take() {
            id.remove();
        }
        if let Some(id) = alert_source.take() {
            id.remove();
        }
        if let Some(id) = launch_sync.take() {
            id.remove();
        }
        if let Some(id) = periodic_sync.take() {
            id.remove();
        }
    });

    // Each command re-triggers the control that already performs it rather
    // than repeating its body, so a shortcut can't drift from the button it
    // shadows. View switching activates the toggle instead of calling
    // `set_view_mode`, because the toggle is what the header draws — bypassing
    // it would change the grid while the header still claimed the old mode.
    //
    // The controller stays on the default (bubble) phase, so a focused entry
    // sees the key first and only unclaimed presses reach here.
    let key_controller = gtk::EventControllerKey::new();
    let ui_for_keys = ui.clone();
    key_controller.connect_key_pressed(clone!(
        #[strong]
        today_button,
        #[strong]
        prev_button,
        #[strong]
        next_button,
        #[strong]
        new_event_button,
        #[strong]
        search_button,
        #[strong]
        year_toggle,
        #[strong]
        month_toggle,
        #[strong]
        week_toggle,
        #[strong]
        day_toggle,
        move |controller, key, _, state| {
            // A popover (the inspector, a menu) is its own surface. A chord
            // its focused button doesn't claim still bubbles up to here, and
            // must not cut the event the popover is showing.
            let from_popover = |window: &adw::ApplicationWindow| {
                let event_surface = controller.current_event().and_then(|event| event.surface());
                event_surface.is_some() && event_surface != window.surface()
            };
            let dialog_open = controller
                .widget()
                .and_downcast::<adw::ApplicationWindow>()
                .is_some_and(|window| window.visible_dialog().is_some() || from_popover(&window));
            let Some(command) = grid_command(key, state, dialog_open) else {
                return glib::Propagation::Proceed;
            };
            match command {
                KeyCommand::Undo => ui_for_keys.step_history(HistoryStep::Undo),
                KeyCommand::Redo => ui_for_keys.step_history(HistoryStep::Redo),
                KeyCommand::Today => today_button.emit_clicked(),
                KeyCommand::Previous => prev_button.emit_clicked(),
                KeyCommand::Next => next_button.emit_clicked(),
                KeyCommand::NewEvent => new_event_button.emit_clicked(),
                KeyCommand::Search => search_button.emit_clicked(),
                // Setting an already-active toggle emits nothing, which is
                // exactly the wanted no-op.
                KeyCommand::ViewYear => year_toggle.set_active(true),
                KeyCommand::ViewMonth => month_toggle.set_active(true),
                KeyCommand::ViewWeek => week_toggle.set_active(true),
                KeyCommand::ViewDay => day_toggle.set_active(true),
                KeyCommand::CopyEvent => ui_for_keys.copy_selected_event(),
                KeyCommand::CutEvent => ui_for_keys.cut_selected_event(),
                KeyCommand::ClearSelection => ui_for_keys.clear_selection(),
                // With no pointer position to read, the paste lands on the day
                // the view is anchored to, at the copy's own time of day. The
                // toast names the day it went to, so the rule is visible rather
                // than something to be remembered.
                KeyCommand::PasteEvent => {
                    let anchored = ui_for_keys.state.borrow().current_date;
                    let target = paste_target(ui_for_keys.slots.selected(), anchored);
                    ui_for_keys.paste_event(target);
                }
            }
            glib::Propagation::Stop
        }
    ));
    window.add_controller(key_controller);

    // Below this width, step the grid's text down a size (style.rs's
    // `window.compact-text` rules) so day columns stay readable instead of
    // ellipsizing everything away.
    let compact = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        960.0,
        adw::LengthUnit::Sp,
    ));
    compact.connect_apply(clone!(
        #[weak]
        window,
        move |_| window.add_css_class("compact-text")
    ));
    compact.connect_unapply(clone!(
        #[weak]
        window,
        move |_| window.remove_css_class("compact-text")
    ));
    window.add_breakpoint(compact);

    if show_window {
        window.present();
    }

    // With no remote accounts, make the next step visible without requiring
    // the user to discover the calendar sidebar first. Dismissing this leaves
    // local calendars fully usable; it returns on a later launch while there
    // are still no online accounts, matching the actual account state without
    // adding a speculative onboarding flag to storage.
    if show_window
        && ui
            .store
            .all_accounts()
            .is_ok_and(|accounts| accounts.is_empty())
    {
        glib::idle_add_local_once(clone!(
            #[strong]
            ui,
            move || open_account_chooser(&ui, true)
        ));
    }

    // Defer everything interactive until the carousel has actually been
    // allocated real geometry. Two problems otherwise: (1) scroll_to()
    // computes its jump as a pixel offset (position * width); called while
    // width is still 0 it silently resolves to an offset of 0 for any
    // target and never leaves the first page. (2) GTK's own startup
    // machinery (toggle-group resolution, the carousel's initial position
    // notify) fires a flurry of signals while the window first realizes;
    // connecting our handlers only after that settles keeps them from
    // being mistaken for real user input.
    //
    // The handlers are connected from the first rebuild's settle callback,
    // not from a timer. Geometry and handler activation then share one clock:
    // previously the rebuild centered itself on the frame clock while the
    // handlers went live on a fixed 125ms wall-clock delay, and on a slow or
    // frame-starved first paint that ordering inverted — `page-changed` was
    // live over a carousel still sitting on page 0, so startup read its own
    // uncentered position as a backward swipe and opened a week early.
    carousel.add_tick_callback(clone!(
        // Weak, and so is the action it parks in `on_settled`: this callback
        // sits on the carousel and that field is the `Ui`'s own, so either
        // held strongly would keep the window's state alive for good.
        #[weak]
        ui,
        #[strong]
        today_button,
        #[strong]
        prev_button,
        #[strong]
        next_button,
        #[strong]
        month_toggle,
        #[strong]
        week_toggle,
        #[strong]
        day_toggle,
        #[strong]
        zoom_box,
        #[strong]
        zoom_out_button,
        #[strong]
        zoom_in_button,
        #[upgrade_or]
        glib::ControlFlow::Break,
        move |carousel, _clock| {
            if carousel.width() <= 0 {
                return glib::ControlFlow::Continue;
            }

            // Re-read the clock rather than trusting the date this closure
            // was built with: a window realizing slowly (or a machine waking
            // into a new day) should still open on today. A date asked for on
            // the command line is left alone — it was asked for.
            let current = ui.state.borrow().current_date;
            ui.state.borrow_mut().current_date = startup_date(
                date,
                ui.date_requested.get(),
                current,
                Local::now().date_naive(),
            );
            // Installed before the rebuild so the settle loop can find it.
            // If something supersedes this rebuild before it lands, the
            // replacement inherits the pending action and connects instead —
            // it lives on `Ui`, not on one loop.
            ui.on_settled.replace(Some(Box::new(clone!(
                #[weak]
                ui,
                #[strong]
                today_button,
                #[strong]
                prev_button,
                #[strong]
                next_button,
                #[strong]
                year_toggle,
                #[strong]
                month_toggle,
                #[strong]
                week_toggle,
                #[strong]
                day_toggle,
                #[strong]
                zoom_box,
                #[strong]
                zoom_out_button,
                #[strong]
                zoom_in_button,
                move || {
                    connect_handlers(
                        &ui,
                        &today_button,
                        &prev_button,
                        &next_button,
                        &year_toggle,
                        &month_toggle,
                        &week_toggle,
                        &day_toggle,
                        &zoom_box,
                        &zoom_out_button,
                        &zoom_in_button,
                    );
                }
            ))));
            ui.reset();
            glib::ControlFlow::Break
        }
    ));
}

fn sweep_due_alerts(ui: &Ui, app: &impl IsA<gio::Application>) {
    let now = Local::now();
    let stored = ui.store.last_alert_check().ok().flatten();
    let since = crate::notify::alert_window(stored, now);
    let Ok(events) = ui
        .store
        .events_between(since, now + ChronoDuration::days(2))
    else {
        return;
    };
    for event in crate::notify::due_alerts(&events, since, now) {
        let notification = gio::Notification::new(&event.title);
        notification.set_body(Some(&crate::notify::notification_body(
            &event,
            now,
            crate::locale::clock(),
            crate::locale::notification_date,
        )));
        // Id'd by occurrence so a repeated send replaces instead
        // of stacking, and each occurrence of a series alerts
        // separately.
        app.send_notification(
            Some(&format!("event-{}-{}", event.id, event.start.timestamp())),
            &notification,
        );
    }
    let _ = ui
        .store
        .set_last_alert_check(crate::notify::next_checkpoint(true, since, now));
}

fn sidebar_actions(
    connect_button: &gtk::Button,
    refresh_button: &gtk::Button,
    manage_button: &gtk::Button,
) -> gtk::Widget {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 8);
    section.add_css_class("sidebar-actions");
    section.set_margin_top(12);
    section.set_margin_bottom(8);
    section.set_margin_start(12);
    section.set_margin_end(12);

    let title = gtk::Label::new(Some("Accounts"));
    title.add_css_class("caption-heading");
    title.add_css_class("dim-label");
    title.set_xalign(0.0);
    title.set_hexpand(true);
    // Keep maintenance compact; connecting is the one primary task here.
    let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    title_row.append(&title);
    title_row.append(refresh_button);
    title_row.append(manage_button);
    section.append(&title_row);
    section.append(connect_button);
    connect_button.add_css_class("sidebar-action-button");

    section.upcast()
}

/// Wires the sidebar's one Refresh control. Its own function so the leak
/// check can wire it the same way `build` does — the button is a field of
/// `Ui`, which makes a strong capture here a cycle rather than a mere
/// reference.
fn connect_refresh_button(ui: &Rc<Ui>) {
    ui.refresh_accounts_button.connect_clicked(clone!(
        #[weak]
        ui,
        move |_| sync_connected_accounts_with_reporting(&ui)
    ));
}

#[allow(clippy::too_many_arguments)]
fn connect_handlers(
    ui: &Rc<Ui>,
    today_button: &gtk::Button,
    prev_button: &gtk::Button,
    next_button: &gtk::Button,
    year_toggle: &gtk::ToggleButton,
    month_toggle: &gtk::ToggleButton,
    week_toggle: &gtk::ToggleButton,
    day_toggle: &gtk::ToggleButton,
    zoom_box: &gtk::Box,
    zoom_out_button: &gtk::Button,
    zoom_in_button: &gtk::Button,
) {
    // Weak: this handler and the pinch gesture below both live on the
    // carousel, which the `Ui` owns.
    ui.carousel.connect_page_changed(clone!(
        #[weak]
        ui,
        move |_, index| {
            // Only a settled carousel can report a swipe. Unsettled, the
            // signal is fallout from our own centering — or from a rebuild
            // that hasn't landed — and acting on it moves the period twice.
            if !ui.sync.get().is_settled() {
                return;
            }
            let Some(delta) = swipe_delta(index) else {
                // A swipe that let go early and sprang back to the middle, or
                // a step's own centering. Nothing moved, but presses queued
                // behind it are still owed.
                ui.apply_pending_steps();
                return;
            };
            // `page-changed` is emitted from the scroll animation's `done`,
            // so by now the carousel is parked on the neighbour and the far
            // page can be recycled at once, in either direction. This used to
            // wait 180 ms before a backward recycle, on the belief that the
            // signal arrived mid-animation; it doesn't, and the wait was a
            // window in which a second swipe or press found the carousel
            // unsettled.
            ui.advance(delta);
        }
    ));

    today_button.connect_clicked(clone!(
        #[weak]
        ui,
        move |_| {
            let today = Local::now().date_naive();
            ui.state.borrow_mut().current_date = today;
            ui.reset();
        }
    ));

    prev_button.connect_clicked(clone!(
        #[weak]
        ui,
        move |_| ui.step(-1)
    ));

    next_button.connect_clicked(clone!(
        #[weak]
        ui,
        move |_| ui.step(1)
    ));

    for (toggle, mode) in [
        (year_toggle, ViewMode::Year),
        (month_toggle, ViewMode::Month),
        (week_toggle, ViewMode::Week),
        (day_toggle, ViewMode::Day),
    ] {
        toggle.connect_toggled(clone!(
            #[weak]
            ui,
            #[weak]
            zoom_box,
            #[weak]
            zoom_out_button,
            #[weak]
            zoom_in_button,
            move |btn| {
                if btn.is_active() {
                    set_view_mode(&ui, mode);
                    ui.reset_keeping_scroll();
                    refresh_zoom_controls(&ui, &zoom_box, &zoom_out_button, &zoom_in_button);
                }
            }
        ));
    }

    zoom_out_button.connect_clicked(clone!(
        // Weak throughout, and note that this button is in its own capture
        // list: a handler that holds the widget it is attached to is a cycle
        // GTK never breaks, which kept both zoom buttons — and through them
        // the whole window state — alive for the life of the process.
        #[weak]
        ui,
        #[weak]
        zoom_box,
        #[weak]
        zoom_out_button,
        #[weak]
        zoom_in_button,
        move |_| {
            adjust_zoom(&ui, -1);
            refresh_zoom_controls(&ui, &zoom_box, &zoom_out_button, &zoom_in_button);
        }
    ));

    zoom_in_button.connect_clicked(clone!(
        // Weak throughout, and note that this button is in its own capture
        // list: a handler that holds the widget it is attached to is a cycle
        // GTK never breaks, which kept both zoom buttons — and through them
        // the whole window state — alive for the life of the process.
        #[weak]
        ui,
        #[weak]
        zoom_box,
        #[weak]
        zoom_out_button,
        #[weak]
        zoom_in_button,
        move |_| {
            adjust_zoom(&ui, 1);
            refresh_zoom_controls(&ui, &zoom_box, &zoom_out_button, &zoom_in_button);
        }
    ));

    // Trackpad pinch-to-zoom (and two-finger touch), like Apple Calendar. The
    // gesture lives on the carousel, which outlives page rebuilds, so it stays
    // attached across reset(). A pinch scales the hour height continuously,
    // relative to where it began. Each frame re-renders only the visible page's
    // grid in place — cheap and flash-free, keeping the pinched-around time
    // fixed — while the offscreen neighbor pages and the saved setting are only
    // reconciled once, when the gesture ends.
    let pinch = gtk::GestureZoom::new();
    let pinch_base_height = Rc::new(Cell::new(0i32));
    pinch.connect_begin(clone!(
        #[weak]
        ui,
        #[strong]
        pinch_base_height,
        move |_, _| pinch_base_height.set(ui.state.borrow().hour_row_height)
    ));
    pinch.connect_scale_changed(clone!(
        #[weak]
        ui,
        #[strong]
        pinch_base_height,
        #[strong]
        zoom_box,
        #[strong]
        zoom_out_button,
        #[strong]
        zoom_in_button,
        move |_, scale| {
            let base = pinch_base_height.get();
            if base == 0 || ui.state.borrow().view_mode == ViewMode::Month {
                return;
            }
            let target = clamp_hour_row_height((base as f64 * scale).round() as i32);
            if target != ui.state.borrow().hour_row_height {
                ui.zoom_visible_page(target);
                refresh_zoom_controls(&ui, &zoom_box, &zoom_out_button, &zoom_in_button);
            }
        }
    ));
    pinch.connect_end(clone!(
        #[weak]
        ui,
        #[strong]
        pinch_base_height,
        move |_, _| {
            if pinch_base_height.get() == 0 || ui.state.borrow().view_mode == ViewMode::Month {
                return;
            }
            // The visible page was re-zoomed live; just persist the result.
            // Neighbor pages stay stale until the next swipe rebuilds them.
            let height = ui.state.borrow().hour_row_height;
            let _ = ui.store.set_setting(ZOOM_SETTING_KEY, &height.to_string());
        }
    ));
    ui.carousel.add_controller(pinch);
    install_hour_grid_swipe_guard(&ui.carousel);
}

/// A `Ui` wired the way [`build`] and [`connect_handlers`] wire one, then
/// dropped — with a weak reference handed back so a test can ask whether
/// anything it was attached to kept it alive.
///
/// Lives beside the wiring rather than in `gui_leaks` for two reasons: `Ui` is
/// private to this module, and a copy of the wiring that drifted from the real
/// thing would check nothing. Everything a window supplies but this doesn't —
/// an application, a presented window, a frame clock — is beside the point
/// here: the cycles are between `Ui` and the widgets it owns.
///
/// See `src/gui_leaks.rs` for why the check matters and how it is run.
///
/// The verdict comes back as a bool rather than the weak reference itself,
/// which would make `Ui` part of this module's public surface for the sake of
/// a test.
#[cfg(test)]
pub(crate) fn a_wired_ui_is_freed_with_its_widgets() -> bool {
    let ui = wire_a_ui_and_drop_it();
    // After the widgets are gone, so a queued source still holding one isn't
    // mistaken for a cycle.
    crate::gui_leaks::drain();
    ui.upgrade().is_none()
}

/// Swaps `content` into `scrolled` without moving the view. The new child has
/// no size until the next layout, and an adjustment without one clamps every
/// offset to the top; so the child's height is measured now and the
/// adjustment configured from it before GTK lays the child out.
///
/// Focus is the other thing that scrolls it: the focused row goes with the old
/// child, a row of the new one takes focus, and the viewport animates to it —
/// even when it is the same calendar's row, if the list was wheeled away from
/// it. So the swap is made with scrolling to focus held off, focus is handed
/// to the same calendar's row, and scrolling to focus comes back once that
/// has settled.
fn swap_scrolled_child(scrolled: &gtk::ScrolledWindow, content: &gtk::Widget) {
    let adjustment = scrolled.vadjustment();
    let offset = adjustment.value();
    let focused_name = scrolled
        .root()
        .and_then(|root| root.focus())
        .filter(|focus| focus.is_ancestor(scrolled))
        .and_then(|focus| named_ancestor(&focus, scrolled));
    // Our own viewport rather than the one `set_child` would wrap the content
    // in, so that scrolling to focus can be held off while focus is put back.
    let viewport = gtk::Viewport::builder()
        .scroll_to_focus(false)
        .child(content)
        .build();
    scrolled.set_child(Some(&viewport));
    let (_, height, _, _) = content.measure(gtk::Orientation::Vertical, scrolled.width());
    if let Some(value) = scroll_restore_target(offset, height as f64, adjustment.page_size()) {
        adjustment.configure(
            value,
            adjustment.lower(),
            height as f64,
            adjustment.step_increment(),
            adjustment.page_increment(),
            adjustment.page_size(),
        );
    }
    if let Some(name) = focused_name
        && let Some(row) = first_widget(content, &|w| w.widget_name() == name)
    {
        row.grab_focus();
    }
    // Tabbing through the list should still bring each row into view.
    glib::idle_add_local_once(clone!(
        #[weak]
        viewport,
        move || viewport.set_scroll_to_focus(true)
    ));
}

/// The nearest widget from `widget` up to (not including) `stop` that has a
/// name of its own, rather than GTK's default of its type name.
fn named_ancestor(widget: &gtk::Widget, stop: &impl IsA<gtk::Widget>) -> Option<String> {
    let mut current = Some(widget.clone());
    while let Some(widget) = current {
        if &widget == stop.upcast_ref() {
            return None;
        }
        let name = widget.widget_name();
        if name != widget.type_().name() {
            return Some(name.to_string());
        }
        current = widget.parent();
    }
    None
}

/// The first widget under `root`, `root` included, depth first, that `keep`
/// accepts.
fn first_widget(root: &gtk::Widget, keep: &dyn Fn(&gtk::Widget) -> bool) -> Option<gtk::Widget> {
    if keep(root) {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(widget) = child {
        if let Some(found) = first_widget(&widget, keep) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

/// Where to put a scrolled list that was at `offset` once its content is
/// `upper` tall: `None` if the view has never been laid out, else the offset,
/// or the bottom if the list got shorter.
fn scroll_restore_target(offset: f64, upper: f64, page_size: f64) -> Option<f64> {
    if page_size <= 0.0 {
        return None;
    }
    Some(offset.min(upper - page_size).max(0.0))
}

/// A `Ui` over `store`, built the way `build` builds one but without a window.
#[cfg(test)]
fn test_ui(store: Rc<Store>) -> Rc<Ui> {
    let carousel = adw::Carousel::builder().build();
    let calendar_list = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let mini_month = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let refresh_accounts_button = gtk::Button::new();
    Rc::new(Ui {
        carousel: carousel.clone(),
        calendar_list: calendar_list.clone(),
        mini_month: mini_month.clone(),
        title_label: gtk::Label::new(None),
        toast_overlay: adw::ToastOverlay::new(),
        state: Rc::new(RefCell::new(State {
            view_mode: ViewMode::Month,
            current_date: Local::now().date_naive(),
            hour_row_height: week_view::DEFAULT_HOUR_ROW_HEIGHT,
        })),
        store,
        config: Rc::new(RefCell::new(Config::default())),
        today: Rc::new(Cell::new(Local::now().date_naive())),
        sync: Rc::new(Cell::new(CarouselSync::default())),
        shown: Cell::new(None),
        pending_refresh: Cell::new(false),
        on_settled: Rc::new(RefCell::new(None)),
        zoom_dirty: Rc::new(Cell::new(false)),
        pending_steps: Cell::new(0),
        activity: Rc::new(AccountActivity::default()),
        refresh_accounts_button: refresh_accounts_button.clone(),
        history: Rc::new(RefCell::new(undo::History::default())),
        history_busy: Rc::new(Cell::new(false)),
        date_requested: Cell::new(false),
        day_toggle: glib::WeakRef::new(),
        selected_event: Rc::new(RefCell::new(None)),
        clipboard: Rc::new(RefCell::new(None)),
        slots: SlotSelection::default(),
        events: EventSelection::default(),
    })
}

/// Scrolls a long sidebar list partway down, then flips a calendar's switch
/// and rebuilds the list the way a finished sync does. Returns where the list
/// was scrolled to and where it sat after each, or why it couldn't be checked.
#[cfg(test)]
pub(crate) fn sidebar_scroll_through_a_toggle_and_a_rebuild() -> Result<(f64, f64, f64), String> {
    let store = Rc::new(Store::open_in_memory().map_err(|e| e.to_string())?);
    let account = store
        .upsert_google_account("someone@example.com", "Someone", "key")
        .map_err(|e| e.to_string())?;
    for n in 0..30 {
        store
            .upsert_google_calendar(
                account,
                &format!("cal{n}"),
                &format!("Calendar {n}"),
                "#3584e4",
                true,
            )
            .map_err(|e| e.to_string())?;
    }
    let ui = test_ui(store);
    ui.reset_calendar_sidebar();
    let window = gtk::Window::builder()
        .default_width(300)
        .default_height(300)
        .child(&ui.calendar_list)
        .build();
    window.present();
    let settle = || {
        let context = glib::MainContext::default();
        let until = std::time::Instant::now() + Duration::from_millis(300);
        while std::time::Instant::now() < until {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    settle();
    // The sidebar keeps this one scrolled window across rebuilds, so its
    // adjustment is where the position is read from throughout.
    let adjustment = first_widget(ui.calendar_list.upcast_ref(), &|w| {
        w.is::<gtk::ScrolledWindow>()
    })
    .and_downcast::<gtk::ScrolledWindow>()
    .ok_or("no scrolled window in the sidebar")?
    .vadjustment();
    if adjustment.upper() - adjustment.page_size() < 400.0 {
        return Err(format!(
            "the list is too short to scroll ({})",
            adjustment.upper()
        ));
    }
    adjustment.set_value(400.0);
    settle();
    let before = adjustment.value();

    // Visible: an account's ExpanderRow holds a hidden switch of its own.
    let switch = first_widget(ui.calendar_list.upcast_ref(), &|w| {
        w.is::<gtk::Switch>() && w.is_visible()
    })
    .and_downcast::<gtk::Switch>()
    .ok_or("no calendar switch in the sidebar")?;
    switch.set_active(!switch.is_active());
    settle();
    let after_toggle = adjustment.value();

    ui.reset_calendar_sidebar();
    settle();
    let after_rebuild = adjustment.value();
    window.destroy();
    Ok((before, after_toggle, after_rebuild))
}

#[cfg(test)]
fn wire_a_ui_and_drop_it() -> std::rc::Weak<Ui> {
    let ui = test_ui(Rc::new(
        Store::open_in_memory().expect("an in-memory database"),
    ));

    connect_refresh_button(&ui);
    ui.reset_calendar_sidebar();
    ui.reset_mini_month();
    ui.reset();
    // Week pages carry the timed grid and its drag controller, which a month
    // page has none of.
    set_view_mode(&ui, ViewMode::Week);
    ui.reset();

    let today_button = gtk::Button::new();
    let prev_button = gtk::Button::new();
    let next_button = gtk::Button::new();
    let year_toggle = gtk::ToggleButton::new();
    let month_toggle = gtk::ToggleButton::builder().group(&year_toggle).build();
    let week_toggle = gtk::ToggleButton::builder().group(&year_toggle).build();
    let day_toggle = gtk::ToggleButton::builder().group(&year_toggle).build();
    let zoom_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let zoom_out_button = gtk::Button::new();
    let zoom_in_button = gtk::Button::new();
    connect_handlers(
        &ui,
        &today_button,
        &prev_button,
        &next_button,
        &year_toggle,
        &month_toggle,
        &week_toggle,
        &day_toggle,
        &zoom_box,
        &zoom_out_button,
        &zoom_in_button,
    );

    let weak = Rc::downgrade(&ui);
    drop(ui);
    // Every widget above is a local, so the caller sees the weak reference only
    // after they have all been dropped.
    weak
}

/// How much one zoom-button press changes the hour height, in px.
const ZOOM_BUTTON_STEP: i32 = 12;

/// The scroll container of a timed page: the page root's last child, below
/// the header and all-day rows. `None` for a month or year page.
fn timed_grid_of(page: &gtk::Widget) -> Option<gtk::ScrolledWindow> {
    page.last_child().and_downcast::<gtk::ScrolledWindow>()
}

/// The launch sync can be cancelled if the window closes before it runs.
fn schedule_launch_sync(action: impl FnOnce() + 'static) -> Rc<Cell<Option<glib::SourceId>>> {
    let pending = Rc::new(Cell::new(None));
    let completed = pending.clone();
    pending.set(Some(glib::timeout_add_local_once(
        Duration::from_millis(100),
        move || {
            // GLib removes a one-shot source after it fires. Forget its id
            // first, so closing the window cannot try to remove it twice.
            completed.take();
            action();
        },
    )));
    pending
}

/// Events that belong on the page for `date` in `mode`.
fn page_events(store: &Store, mode: ViewMode, date: NaiveDate) -> Vec<Event> {
    let (start, end) = match mode {
        ViewMode::Year => year_bounds(date),
        ViewMode::Month => month_grid_bounds(date),
        ViewMode::Week => week_bounds(date),
        ViewMode::Day => day_bounds(date),
    };
    store
        .events_between(store::day_start(start), store::day_start(end))
        .unwrap_or_default()
}

/// Depth-first, sets `margin` on every "now" indicator in the subtree. The
/// indicator has no indicator descendants, so its subtree isn't recursed into.
fn move_now_indicators(widget: &gtk::Widget, margin: i32) {
    if widget.widget_name().as_str() == week_view::NOW_INDICATOR_WIDGET_NAME {
        widget.set_margin_top(margin);
        return;
    }
    let mut child = widget.first_child();
    while let Some(node) = child {
        move_now_indicators(&node, margin);
        child = node.next_sibling();
    }
}

/// Sync the zoom control's visibility (week and day views only) and each
/// button's sensitivity (disabled once the smallest/largest height is reached)
/// to the current state.
fn refresh_zoom_controls(
    ui: &Rc<Ui>,
    zoom_box: &gtk::Box,
    zoom_out_button: &gtk::Button,
    zoom_in_button: &gtk::Button,
) {
    let state = ui.state.borrow();
    // Only the timed views have a day to stretch; month and year are grids of
    // dates with no hour axis to zoom.
    zoom_box.set_visible(!matches!(state.view_mode, ViewMode::Month | ViewMode::Year));
    zoom_out_button.set_sensitive(state.hour_row_height > week_view::MIN_HOUR_ROW_HEIGHT);
    zoom_in_button.set_sensitive(state.hour_row_height < week_view::MAX_HOUR_ROW_HEIGHT);
}

/// Steps the zoom by `steps` button-steps (negative compresses, positive
/// stretches): re-render the visible page in place and persist. A no-op once
/// the end of the range is reached.
fn adjust_zoom(ui: &Rc<Ui>, steps: i32) {
    let current = ui.state.borrow().hour_row_height;
    let target = clamp_hour_row_height(current + steps * ZOOM_BUTTON_STEP);
    if target == current {
        return;
    }
    ui.zoom_visible_page(target);
    let _ = ui.store.set_setting(ZOOM_SETTING_KEY, &target.to_string());
}

fn set_view_mode(ui: &Rc<Ui>, view_mode: ViewMode) {
    ui.state.borrow_mut().view_mode = view_mode;
    let _ = ui
        .store
        .set_setting(ViewMode::SETTING_KEY, view_mode.as_setting());
}

fn remote_event_handler(ui: &Rc<Ui>, event: &Event) -> Option<event_dialog::RemoteEvent> {
    match event.account_provider.as_deref() {
        Some("google") => {
            let Some(config) = ui.config.borrow().google.clone() else {
                return Some(event_dialog::RemoteEvent::Unavailable(
                    "Google is not configured on this machine".to_string(),
                ));
            };
            let (Some(token_key), Some(calendar_id), Some(event_id)) = (
                event.account_token_key.clone(),
                event.google_calendar_id.clone(),
                event.google_event_id.clone(),
            ) else {
                return Some(event_dialog::RemoteEvent::Unavailable(
                    "This Google event is missing sync metadata".to_string(),
                ));
            };
            Some(event_dialog::RemoteEvent::Google {
                config,
                token_key,
                calendar_id,
                event_id,
                series_id: match ui.store.google_series_id(event.id) {
                    Ok(id) => id,
                    Err(error) => {
                        return Some(event_dialog::RemoteEvent::Unavailable(error.to_string()));
                    }
                },
            })
        }
        Some("webcal") => Some(event_dialog::RemoteEvent::Unavailable(
            subscription::READ_ONLY.to_string(),
        )),
        Some(provider @ ("icloud" | "caldav")) => {
            let (Some(username), Some(token_key), Some(event_href)) = (
                event.account_provider_id.clone(),
                event.account_token_key.clone(),
                event.icloud_event_id.clone(),
            ) else {
                return Some(event_dialog::RemoteEvent::Unavailable(
                    "This event is missing sync metadata".to_string(),
                ));
            };
            let base_url = match caldav_base_url(provider, event.account_server_url.as_deref()) {
                Ok(base_url) => base_url,
                Err(error) => return Some(event_dialog::RemoteEvent::Unavailable(error)),
            };
            Some(event_dialog::RemoteEvent::Caldav {
                base_url,
                username,
                token_key,
                event_href,
            })
        }
        _ => None,
    }
}

/// The CalDAV base URL for a synced calendar/event: iCloud's fixed root, or a
/// generic account's stored `server_url`.
fn caldav_base_url(provider: &str, server_url: Option<&str>) -> Result<String, String> {
    match provider {
        "icloud" => Ok(icloud::ICLOUD_CALDAV_ROOT.to_string()),
        _ => server_url
            .map(str::to_string)
            .ok_or_else(|| "This CalDAV account is missing its server address".to_string()),
    }
}

fn create_targets(ui: &Rc<Ui>) -> Vec<event_dialog::TargetChoice> {
    ui.store
        .calendar_connections()
        .unwrap_or_default()
        .into_iter()
        .filter(|calendar| !subscription::is_read_only(calendar.provider.as_deref()))
        .map(|calendar| {
            let visible = calendar.visible;
            let name = provider::calendar_label(
                &calendar.name,
                calendar.provider.as_deref(),
                calendar.provider_account_id.as_deref(),
            );
            let target = match calendar.provider.as_deref() {
                Some("google") => match (
                    ui.config.borrow().google.clone(),
                    calendar.token_key,
                    calendar.google_calendar_id,
                ) {
                    (Some(config), Some(token_key), Some(google_calendar_id)) => {
                        event_dialog::CreateTarget::Google {
                            calendar_id: calendar.id,
                            name,
                            config,
                            token_key,
                            google_calendar_id,
                        }
                    }
                    _ => event_dialog::CreateTarget::Unavailable {
                        calendar_id: calendar.id,
                        name,
                        error: "Google calendar is not configured on this machine".to_string(),
                    },
                },
                Some(provider @ ("icloud" | "caldav")) => match (
                    calendar.provider_account_id,
                    calendar.token_key,
                    calendar.icloud_calendar_id,
                    caldav_base_url(provider, calendar.server_url.as_deref()),
                ) {
                    (Some(username), Some(token_key), Some(calendar_href), Ok(base_url)) => {
                        event_dialog::CreateTarget::Caldav {
                            calendar_id: calendar.id,
                            name,
                            base_url,
                            username,
                            token_key,
                            calendar_href,
                        }
                    }
                    _ => event_dialog::CreateTarget::Unavailable {
                        calendar_id: calendar.id,
                        name,
                        error: "CalDAV calendar is missing sync metadata".to_string(),
                    },
                },
                _ => event_dialog::CreateTarget::Local {
                    calendar_id: calendar.id,
                    name,
                },
            };
            event_dialog::TargetChoice { target, visible }
        })
        .collect()
}

/// Now, rounded up to the next :00 or :30 — a sensible default start time
/// for a brand new event created via the header button (as opposed to
/// clicking a specific day/slot, which uses that exact time instead).
fn next_half_hour() -> DateTime<Local> {
    use chrono::Timelike;
    let now = Local::now();
    let minutes_to_add = 30 - (now.minute() % 30);
    (now + chrono::Duration::minutes(minutes_to_add as i64))
        .with_second(0)
        .and_then(|dt| dt.with_nanosecond(0))
        .unwrap_or(now)
}

/// Google API errors carry the full HTML error page as their body; showing
/// all of that in a toast is unreadable (and was actually crashing the
/// toast's markup parser on the `<html lang=e...>` tag). Just the first
/// line — `Google API error (404 Not Found): <!DOCTYPE html>` — is plenty
/// to identify what went wrong.
fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s)
}

/// A toast's title is Pango markup, and what goes into one here is event
/// titles, calendar names and provider error bodies — none of it ours. Left
/// raw, "Q&A" renders as a blank toast and a title from a shared calendar can
/// draw a link. Every toast is built through this.
fn toast_markup(message: &str) -> String {
    glib::markup_escape_text(first_line(message)).to_string()
}

fn plain_toast(message: &str) -> adw::Toast {
    adw::Toast::new(&toast_markup(message))
}

fn show_startup_error(app: &adw::Application, error: &str, date: Option<NaiveDate>) {
    let data_directory = crate::xdg::data_home().join("calix");
    let open_directory = data_directory
        .ancestors()
        .find(|path| path.exists())
        .unwrap_or_else(|| std::path::Path::new("/"))
        .to_path_buf();
    let diagnostic = format!(
        "Calix could not open its local calendar database.\n\nDatabase folder: {}\nError: {error}",
        data_directory.display()
    );
    let status = adw::StatusPage::builder()
        .icon_name("dialog-error-symbolic")
        .title("Calix couldn’t open your calendars")
        .description("Your data has not been deleted. Check the database folder’s permissions, then retry. You can copy the diagnostic below when asking for help.")
        .build();
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.set_halign(gtk::Align::Center);

    let retry = gtk::Button::with_label("Retry");
    retry.add_css_class("suggested-action");
    let open_folder = gtk::Button::with_label("Open data location");
    let copy = gtk::Button::with_label("Copy diagnostic");
    actions.append(&retry);
    actions.append(&open_folder);
    actions.append(&copy);
    status.set_child(Some(&actions));

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Calix")
        .default_width(560)
        .default_height(360)
        .content(&status)
        .build();
    retry.connect_clicked(clone!(
        #[weak]
        window,
        #[weak]
        app,
        move |_| {
            window.close();
            build(&app, date, true);
        }
    ));
    open_folder.connect_clicked(move |_| {
        let Ok(uri) = url::Url::from_directory_path(&open_directory) else {
            eprintln!(
                "calix: could not make a file URL for {}",
                open_directory.display()
            );
            return;
        };
        if let Err(error) = gtk::gio::AppInfo::launch_default_for_uri(
            uri.as_str(),
            None::<&gtk::gio::AppLaunchContext>,
        ) {
            eprintln!("calix: could not open database folder: {error}");
        }
    });
    copy.connect_clicked(move |_| {
        if let Some(display) = gtk::gdk::Display::default() {
            display.clipboard().set_text(&diagnostic);
        }
    });
    window.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_session_is_reused_instead_of_starting_a_second_alert_loop() {
        assert_eq!(session_action(true), SessionAction::Reuse);
        assert_eq!(session_action(false), SessionAction::Build);
    }

    #[test]
    fn a_scroll_offset_is_not_restored_into_a_view_never_laid_out() {
        // A view that has never been laid out has nothing to restore, and
        // configuring it would invent a page size.
        assert_eq!(scroll_restore_target(400.0, 1200.0, 0.0), None);
    }

    #[test]
    fn a_measured_list_gets_its_offset_back() {
        assert_eq!(scroll_restore_target(400.0, 1200.0, 300.0), Some(400.0));
    }

    #[test]
    fn a_list_that_got_shorter_keeps_as_much_of_the_offset_as_it_can() {
        // A calendar removed by the sync: the bottom of the list, not the top.
        assert_eq!(scroll_restore_target(400.0, 600.0, 300.0), Some(300.0));
        assert_eq!(scroll_restore_target(400.0, 200.0, 300.0), Some(0.0));
    }

    #[test]
    fn completed_launch_sync_leaves_no_timer_for_window_close_to_remove() {
        let ran = Rc::new(Cell::new(false));
        let completed = ran.clone();
        let pending = schedule_launch_sync(move || completed.set(true));
        while !ran.get() {
            glib::MainContext::default().iteration(true);
        }
        assert!(
            pending.take().is_none(),
            "completed timers must not be removed again"
        );
    }

    #[test]
    fn the_window_hides_on_close_only_when_the_process_must_keep_running() {
        assert!(hide_window_instead_of_destroying(true));
        assert!(!hide_window_instead_of_destroying(false));
    }

    #[test]
    fn logind_is_subscribed_once_per_process() {
        assert!(should_subscribe_to_logind(false));
        assert!(!should_subscribe_to_logind(true));
    }

    #[test]
    fn toast_text_is_shown_as_written_not_read_as_markup() {
        assert_eq!(
            toast_markup("Copied \u{201c}Q&A <a href=\"x\">here</a>\u{201d}"),
            "Copied \u{201c}Q&amp;A &lt;a href=&quot;x&quot;&gt;here&lt;/a&gt;\u{201d}"
        );
    }

    #[test]
    fn a_toast_shows_only_the_first_line_of_a_provider_error() {
        assert_eq!(
            toast_markup("Couldn't move event: Google API error (404)\n<!DOCTYPE html>\n<html>"),
            "Couldn&apos;t move event: Google API error (404)"
        );
    }

    #[test]
    fn a_date_asked_of_a_background_session_survives_its_first_draw() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 9).unwrap();
        let christmas = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let built_yesterday = NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
        // Autostarted with no date, then `calix 2026-12-25` before any frame.
        assert_eq!(startup_date(None, true, christmas, today), christmas);
        // Autostarted and merely shown later: the clock decides.
        assert_eq!(startup_date(None, false, built_yesterday, today), today);
        // Launched on a date: that date.
        assert_eq!(
            startup_date(Some(christmas), false, christmas, today),
            christmas
        );
    }
}
