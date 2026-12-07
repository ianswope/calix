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

/// A command reachable from the keyboard.
///
/// Kept separate from the widgets that perform it so the mapping is a pure
/// function: which key means what is the part worth testing, and it needs no
/// display to check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyCommand {
    Undo,
    Redo,
    Today,
    Previous,
    Next,
    ViewYear,
    ViewMonth,
    ViewWeek,
    ViewDay,
    NewEvent,
    Search,
    CopyEvent,
    CutEvent,
    PasteEvent,
    ClearSelection,
}

/// Maps a keypress to the command it triggers, or `None` to let it through.
///
/// Every binding requires Ctrl. Plain keys are deliberately unbound: this
/// controller sits on the window, so an unmodified letter reaching it would be
/// a letter the user was typing into an event title. Requiring a modifier is
/// what keeps a global shortcut from eating text entry.
/// The command a key press means for the grid. A dialog on screen takes all of
/// them: it sits inside the window, so a chord its focused widget doesn't
/// claim bubbles up here, and Ctrl+X on a switch would otherwise delete the
/// event behind the dialog.
fn grid_command(key: gdk::Key, state: gdk::ModifierType, dialog_open: bool) -> Option<KeyCommand> {
    if dialog_open {
        return None;
    }
    key_command(key, state)
}

/// The selected event as the store holds it now. The selection is taken at
/// click time and outlives edits, drags and syncs, so what goes on the
/// clipboard — and into the undo record of a cut — is read fresh. `None`
/// means the row is gone.
fn current_selection(snapshot: &Event, stored: Option<Event>) -> Option<Event> {
    let stored = stored?;
    // A local series is one row drawn many times. The row says what the event
    // is; the click says which day of it was meant.
    if stored.recurrence.is_some() {
        let length = stored.end - stored.start;
        return Some(Event {
            start: snapshot.start,
            end: snapshot.start + length,
            ..stored
        });
    }
    Some(stored)
}

fn key_command(key: gdk::Key, state: gdk::ModifierType) -> Option<KeyCommand> {
    // Escape is the one binding that takes no modifier. It can afford to:
    // nothing on the grid is a text field, and an Escape meant for a popover,
    // a menu or a dialog is claimed by that popover, menu or dialog long
    // before it reaches the window.
    if key == gdk::Key::Escape {
        return (state - gdk::ModifierType::LOCK_MASK)
            .is_empty()
            .then_some(KeyCommand::ClearSelection);
    }
    // Caps Lock rides along on ordinary presses and says nothing about
    // intent, so it's ignored. Alt, Super, Hyper and Meta do change intent, so
    // a chord carrying one of them belongs to some other binding, not ours.
    let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
    let other = state.intersects(
        gdk::ModifierType::ALT_MASK
            | gdk::ModifierType::SUPER_MASK
            | gdk::ModifierType::HYPER_MASK
            | gdk::ModifierType::META_MASK,
    );
    if !ctrl || other {
        return None;
    }
    match key {
        // Shift is meaningful for exactly this pair, because Ctrl+Shift+Z is
        // the redo chord everyone arrives with. It is read off the modifier
        // rather than the uppercase keyval so a stuck Lock key can't reverse
        // the command — see `caps_lock_does_not_turn_an_undo_into_a_redo`.
        gdk::Key::z | gdk::Key::Z => {
            if state.contains(gdk::ModifierType::SHIFT_MASK) {
                Some(KeyCommand::Redo)
            } else {
                Some(KeyCommand::Undo)
            }
        }
        gdk::Key::y | gdk::Key::Y => Some(KeyCommand::Redo),
        // Numbered left-to-right as the header's toggles read, so the digit
        // matches what the eye sees. Apple numbers by its View menu instead,
        // which would put Day on Ctrl+1 while Month sits leftmost on screen.
        gdk::Key::_1 | gdk::Key::KP_1 => Some(KeyCommand::ViewYear),
        gdk::Key::_2 | gdk::Key::KP_2 => Some(KeyCommand::ViewMonth),
        gdk::Key::_3 | gdk::Key::KP_3 => Some(KeyCommand::ViewWeek),
        gdk::Key::_4 | gdk::Key::KP_4 => Some(KeyCommand::ViewDay),
        gdk::Key::t | gdk::Key::T => Some(KeyCommand::Today),
        gdk::Key::n | gdk::Key::N => Some(KeyCommand::NewEvent),
        gdk::Key::f | gdk::Key::F => Some(KeyCommand::Search),
        // The clipboard pair reaches this controller only when no entry has
        // the focus, so Ctrl+C over the grid copies the selected event while
        // Ctrl+C inside a text field still copies text.
        gdk::Key::c | gdk::Key::C => Some(KeyCommand::CopyEvent),
        gdk::Key::x | gdk::Key::X => Some(KeyCommand::CutEvent),
        gdk::Key::v | gdk::Key::V => Some(KeyCommand::PasteEvent),
        gdk::Key::Left | gdk::Key::KP_Left => Some(KeyCommand::Previous),
        gdk::Key::Right | gdk::Key::KP_Right => Some(KeyCommand::Next),
        _ => None,
    }
}

use crate::views::CreateFn;
use crate::views::EditFn;
/// Work parked until a rebuild verifiably centers the carousel, run once.
type SettledFn = Rc<RefCell<Option<Box<dyn FnOnce()>>>>;

/// What account work is in flight: a sync per provider, and the one
/// interactive sign-in that has no dialog of its own to disable.
///
/// This used to be read off three `gtk::Button`s that were built but never
/// added to the sidebar, with `sensitive` standing in for "idle". Nothing
/// owned them, so they were finalized as soon as `build_window` returned and
/// every `#[weak]` upgrade afterwards failed silently: no sync at launch, none
/// on the timer, none after resume, and a Connect/Refresh/Manage row that did
/// nothing. Application state doesn't belong in a widget that isn't on screen
/// — least of all one nothing is holding.
#[derive(Default)]
struct AccountActivity {
    syncing: [Cell<bool>; provider::ALL.len()],
    signing_in: Cell<bool>,
    sync_refresh_pending: Cell<bool>,
    /// The failure the last sync of each provider announced, if any, so the
    /// quarter-hourly pass can tell a standing failure from a new one — see
    /// [`sync::failure_is_news`].
    last_reported: [RefCell<Option<String>>; provider::ALL.len()],
}

impl AccountActivity {
    /// Only the first changed result schedules a refresh. The short delay
    /// combines nearby completions without waiting for a slower provider.
    fn queue_sync_refresh(&self, changed: bool) -> bool {
        changed && !self.sync_refresh_pending.replace(true)
    }

    fn finish_sync_refresh(&self) {
        self.sync_refresh_pending.set(false);
    }

    fn slot(&self, provider: Provider) -> &Cell<bool> {
        let index = provider::ALL
            .iter()
            .position(|candidate| *candidate == provider)
            .expect("every Provider is one of provider::ALL");
        &self.syncing[index]
    }

    /// Claims `provider` for a new sync. `false` means one is already running
    /// and the caller must not start a second.
    fn start_sync(&self, provider: Provider) -> bool {
        !self.slot(provider).replace(true)
    }

    fn finish_sync(&self, provider: Provider) {
        self.slot(provider).set(false);
    }

    fn is_syncing(&self, provider: Provider) -> bool {
        self.slot(provider).get()
    }

    /// Whether any provider is mid-sync — what the one Refresh control shows.
    fn any_sync_in_flight(&self) -> bool {
        self.syncing.iter().any(Cell::get)
    }

    fn last_reported(&self, provider: Provider) -> Option<String> {
        let index = provider::ALL
            .iter()
            .position(|candidate| *candidate == provider)
            .expect("every Provider is one of provider::ALL");
        self.last_reported[index].borrow().clone()
    }

    fn set_last_reported(&self, provider: Provider, failure: Option<String>) {
        let index = provider::ALL
            .iter()
            .position(|candidate| *candidate == provider)
            .expect("every Provider is one of provider::ALL");
        *self.last_reported[index].borrow_mut() = failure;
    }

    /// Claims the interactive sign-in. `false` means one is already open.
    ///
    /// Only the Google flow needs this: it hands off to a browser with no
    /// dialog left on screen, so without a guard a second click starts a
    /// second OAuth round-trip and a second redirect listener.
    fn start_sign_in(&self) -> bool {
        !self.signing_in.replace(true)
    }

    fn finish_sign_in(&self) {
        self.signing_in.set(false);
    }
}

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

/// Index of the "current" page among the three (prev, current, next) pages a
/// rebuild appends to the carousel.
const MIDDLE_PAGE: f64 = 1.0;

/// How close `AdwCarousel:position` must sit to a page index to count as
/// parked on it. The property is a float that animates, so an exact compare
/// would never match.
const POSITION_EPSILON: f64 = 1e-6;

/// Tracks which rebuild owns the carousel and whether that rebuild has been
/// confirmed to sit on its middle page.
///
/// A single "rebuilding" boolean can't do this job. It records *that* a
/// rebuild is in flight but not *which*, so whichever settle loop happened to
/// finish last cleared the guard for everybody — including a loop belonging to
/// a rebuild that had already been superseded. With the guard down and the
/// carousel still parked somewhere else, the next `page-changed` read as a
/// user swipe and moved the period a second time.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CarouselSync {
    /// Bumped by every rebuild. The current value names the only rebuild
    /// whose settle loop is still allowed to speak for the carousel.
    generation: u64,
    /// The generation whose recentering was actually confirmed on screen.
    settled: Option<u64>,
}

impl CarouselSync {
    /// Claims the carousel for a new rebuild, invalidating any in-flight one,
    /// and returns the generation that rebuild should identify itself by.
    fn begin_rebuild(&mut self) -> u64 {
        self.generation += 1;
        self.settled = None;
        self.generation
    }

    /// Records that `generation` verified itself parked on the middle page. A
    /// superseded generation is ignored, so a late loop can never vouch for a
    /// newer rebuild it knows nothing about.
    fn mark_settled(&mut self, generation: u64) {
        if self.owns(generation) {
            self.settled = Some(generation);
        }
    }

    /// Whether a settle loop running as `generation` is still authoritative.
    fn owns(&self, generation: u64) -> bool {
        generation == self.generation
    }

    /// Whether the carousel is verifiably parked where the model says it is.
    /// This is the only state in which `page-changed` means "the user
    /// swiped" — at any other moment it's fallout from our own scrolling,
    /// or from a rebuild that hasn't landed yet.
    fn is_settled(&self) -> bool {
        self.settled == Some(self.generation)
    }
}

/// Everything one frame of the recentering loop can observe.
#[derive(Debug, Clone, Copy)]
struct SettleFrame {
    /// This loop's generation is still the current one.
    owns_carousel: bool,
    /// The page this loop is centering on is still in the carousel.
    page_attached: bool,
    /// Carousel width. Zero means no allocation yet, or a frame clock stalled
    /// while the screen is blanked/locked, and `scroll_to` would silently
    /// no-op because it resolves its jump as `position * width`.
    width: i32,
    /// `AdwCarousel:position`, in pages.
    position: f64,
    /// This loop has already issued a `scroll_to` of its own, with real
    /// geometry, for its own rebuild.
    scrolled: bool,
}

/// What one frame-clock step of recentering a rebuilt carousel should do.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum SettleAction {
    /// Superseded by a newer rebuild — stop without touching shared state.
    Abandon,
    /// No real geometry yet — a scroll issued now would silently stay on
    /// page 0, so keep waiting for frames.
    Wait,
    /// Not verifiably centered by *this* rebuild yet — issue a scroll and
    /// check again next frame.
    Scroll,
    /// Centered by this rebuild and parked there — `page-changed` can be
    /// trusted again.
    Done,
}

fn settle_action(frame: SettleFrame) -> SettleAction {
    if !frame.owns_carousel || !frame.page_attached {
        SettleAction::Abandon
    } else if frame.width <= 0 {
        SettleAction::Wait
    } else if !frame.scrolled || (frame.position - MIDDLE_PAGE).abs() > POSITION_EPSILON {
        // `scrolled` is what makes a position reading trustworthy. A rebuild
        // that inherits a stale 1.0 from the rebuild it replaced would
        // otherwise declare itself centered without ever having scrolled,
        // leaving whatever page was already showing on screen.
        SettleAction::Scroll
    } else {
        SettleAction::Done
    }
}

/// Which end of the carousel a one-period step swaps out.
///
/// A swipe leaves the page the user is now looking at attached at the near end.
/// Only the far page — two periods stale, and offscreen — may be replaced.
/// Destroying the visible page mid-animation makes the whole view flicker, and
/// so does inserting a fresh page: the carousel draws a page at full size for
/// the frame it is still "size 0", stacked on the week the swipe just reached.
/// A timed view moves the far page instead (`reorder_to`). Month and year have
/// no hour grid to refill in place, so they still drop and insert.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct RecyclePlan {
    /// Remove the carousel's first child rather than its last.
    drop_first: bool,
    /// Insert the replacement at the front rather than appending it.
    insert_first: bool,
    /// Move the far page here. `-1` is the end of the carousel.
    reorder_to: i32,
}

fn recycle_plan(delta: i32) -> RecyclePlan {
    if delta > 0 {
        RecyclePlan {
            drop_first: true,
            insert_first: false,
            reorder_to: -1,
        }
    } else {
        RecyclePlan {
            drop_first: false,
            insert_first: true,
            reorder_to: 0,
        }
    }
}

/// Where libadwaita 1.10 leaves `position` when `size_allocate` applies a
/// reorder's `position_shift`.
///
/// The shift is clamped to `0..=shift + last_child.snap_point`, and those
/// snap points still describe the order from before the children moved.
/// Moving the first page to the end leaves that last snap at 0 and the shift
/// at -1, so a carousel parked on the last page clamps to 0: the page just
/// swiped away from.
#[cfg(test)]
fn position_after_shift_clamp(position: f64, shift: f64, last_stale_snap: f64) -> f64 {
    let upper = (shift + last_stale_snap).max(0.0);
    (position + shift).clamp(0.0, upper)
}

/// Puts `page` on screen after a reorder, before the next paint.
///
/// `reorder` only stores a `position_shift` and flags the carousel so
/// `scroll_to` waits for idle. The shift is applied in `size_allocate`, which
/// clamps it as `position_after_shift_clamp` describes, and that clamped
/// position is what paints — the idle scroll corrects it one frame too late.
/// Allocating here consumes the shift and clears the flag, so the scroll runs
/// before paint instead of after it.
fn park_after_reorder(carousel: &adw::Carousel, page: &gtk::Widget) {
    let width = carousel.width();
    let height = carousel.height();
    if width > 0 && height > 0 {
        carousel.allocate(width, height, -1, None);
    }
    carousel.scroll_to(page, false);
}

/// Which way a landed `page-changed` index moves the period, if at all.
/// Index 1 is the middle page — where every rebuild parks the carousel — so
/// landing there is our own centering, never a swipe.
fn swipe_delta(index: u32) -> Option<i32> {
    match index {
        0 => Some(-1),
        2 => Some(1),
        _ => None,
    }
}

/// How many pages a full rebuild leaves in the carousel: previous, current
/// and next.
const PAGES_PER_REBUILD: u32 = 3;

/// Which carousel child a one-period step should animate onto, with three
/// pages parked on the middle one.
///
/// The inverse of `swipe_delta`. Landing on index 0 or 2 makes the carousel
/// emit the same `page-changed` a swipe would, so a button press and a swipe
/// finish down one path instead of two. Anything but a single period has no
/// neighbour already built to move onto.
fn step_target_index(delta: i32) -> Option<u32> {
    match delta {
        -1 => Some(0),
        1 => Some(2),
        _ => None,
    }
}

/// What an arrow press should do, given the carousel it finds.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum StepAction {
    /// Animate onto this neighbour; `page-changed` finishes the move.
    Animate(u32),
    /// A step is already in flight, or a rebuild is still landing. Hold this
    /// press until the carousel settles, then take it from there.
    Queue,
    /// Nothing trustworthy to animate onto: rebuild around the new date.
    Rebuild,
}

/// Which of those a press of `delta` periods gets.
///
/// A press during an animation used to be either lost — the carousel was
/// already heading for that page — or, in the frames after it landed, turned
/// into a full rebuild of all three pages under the user's eyes. Queueing it
/// gives "two presses, two periods" without either.
fn step_action(delta: i32, settled: bool, n_pages: u32, position: f64) -> StepAction {
    let Some(index) = step_target_index(delta) else {
        return StepAction::Rebuild;
    };
    // Unsettled comes before the page count: mid-recycle the carousel may
    // briefly hold a page on its way out, and that is a reason to wait, not
    // to rebuild.
    if !settled {
        return StepAction::Queue;
    }
    if n_pages != PAGES_PER_REBUILD {
        return StepAction::Rebuild;
    }
    if (position - MIDDLE_PAGE).abs() > POSITION_EPSILON {
        return StepAction::Queue;
    }
    StepAction::Animate(index)
}

/// How to apply the presses that queued up while the carousel was busy: one
/// more period animates like the press it was; a run of them jumps in a single
/// rebuild rather than a parade of animations the user has stopped watching.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum PendingSteps {
    None,
    Animate(i32),
    Jump(i32),
}

fn pending_steps_plan(pending: i32) -> PendingSteps {
    match pending {
        0 => PendingSteps::None,
        -1 | 1 => PendingSteps::Animate(pending),
        _ => PendingSteps::Jump(pending),
    }
}

/// Whether the page at `index` is the one being looked at, and so the one
/// whose scrolling the other two follow. `position` is `AdwCarousel:position`,
/// which sits on a whole index when parked and between two mid-swipe. Only one
/// page drives at a time; were two to, a neighbour whose range is shorter —
/// a taller all-day row leaves it less to scroll — would clamp and push the
/// visible page back up.
fn page_drives_siblings(index: usize, position: f64) -> bool {
    (position - index as f64).abs() < 0.5
}

/// How much more horizontal than vertical a touchpad sample must be before
/// it belongs to the week carousel. This is the factor libadwaita's swipe
/// tracker uses, so a gesture the carousel will reject is left to the hour
/// grid and one it will take is not.
const SWIPE_AXIS_FACTOR: f64 = 1.2;

/// Whether this touchpad sample is a horizontal page change.
///
/// `None` when the sample has no movement — a stop at the end of a gesture
/// must not decide the axis. A real trackpad swipe is almost never a pure
/// horizontal line; the vertical crumbs are what the hour grid latches onto.
fn touchpad_swipe_is_horizontal(dx: f64, dy: f64) -> Option<bool> {
    if dx == 0.0 && dy == 0.0 {
        return None;
    }
    Some(dx.abs() >= dy.abs() * SWIPE_AXIS_FACTOR)
}

/// The axis a touchpad gesture has settled on.
///
/// The first sample that actually moves locks it. Later samples must not
/// reopen the question: once the hour grid has accepted a vertical delta it
/// eats every event after that, including the horizontal ones that were
/// changing the week, and the hours jump for the rest of the swipe.
fn lock_touchpad_axis(locked: Option<bool>, dx: f64, dy: f64) -> Option<bool> {
    locked.or_else(|| touchpad_swipe_is_horizontal(dx, dy))
}

/// What a quiet redraw — a sync, a save, an undo — should do with the carousel.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum QuietRedraw {
    /// The pages already show this period and the carousel is parked. Swap
    /// the events in place; tearing the page down is the flash.
    Refresh,
    /// Same period, but a swipe is still landing. Refresh once it parks.
    Defer,
    /// The period changed, or this view has no hour grid to refresh.
    Rebuild,
}

/// The period the carousel's pages were built for.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct ShownPeriod {
    mode: ViewMode,
    date: NaiveDate,
}

/// A redraw that does not change the week or the day can keep the pages it
/// already has. Rebuilding them destroys the one on screen, and that is the
/// flash that shows up on its own when a sync lands.
fn quiet_redraw(
    settled: bool,
    n_pages: u32,
    shown: Option<ShownPeriod>,
    mode: ViewMode,
    date: NaiveDate,
) -> QuietRedraw {
    let same_period = shown == Some(ShownPeriod { mode, date });
    let timed = matches!(mode, ViewMode::Week | ViewMode::Day);
    if same_period && timed && settled && n_pages == PAGES_PER_REBUILD {
        QuietRedraw::Refresh
    } else if same_period && timed && !settled {
        QuietRedraw::Defer
    } else {
        QuietRedraw::Rebuild
    }
}

/// Where a timed page should open to show `event`: an hour above its start,
/// so the block sits just below the header rather than flush against it. An
/// all-day event has no hour to show, so the page opens where it normally
/// would.
fn scroll_showing(event: &Event) -> week_view::InitialScroll {
    if event.all_day {
        return week_view::InitialScroll::NowOrMorning;
    }
    let hour = f64::from(event.start.hour()) + f64::from(event.start.minute()) / 60.0;
    week_view::InitialScroll::AtHour((hour - 1.0).max(0.0))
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
            let dialog_open = controller
                .widget()
                .and_downcast::<adw::ApplicationWindow>()
                .is_some_and(|window| window.visible_dialog().is_some());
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

/// Keeps the three timed pages at one scroll offset: whichever page is being
/// looked at drives the other two, so a swipe or a step reveals the neighbour
/// at the same hours rather than at wherever it happened to open.
///
/// Connected once, when the page is built. The handler walks up to the
/// carousel from the page rather than capturing it, and holds the page weakly:
/// the page owns the scroll container that owns the adjustment this sits on.
fn link_page_scroll(page: &gtk::Widget) {
    let Some(scrolled) = timed_grid_of(page) else {
        return;
    };
    scrolled.vadjustment().connect_value_changed(clone!(
        #[weak]
        page,
        move |adjustment| follow_page_scroll(&page, adjustment.value())
    ));
}

fn follow_page_scroll(page: &gtk::Widget, value: f64) {
    let Some(carousel) = page.parent().and_downcast::<adw::Carousel>() else {
        return;
    };
    let mut index = 0;
    let mut child = carousel.first_child();
    while let Some(widget) = child {
        if widget == *page {
            break;
        }
        index += 1;
        child = widget.next_sibling();
    }
    if !page_drives_siblings(index, carousel.position()) {
        return;
    }
    let mut child = carousel.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if widget == *page {
            continue;
        }
        let Some(scrolled) = timed_grid_of(&widget) else {
            continue;
        };
        let adjustment = scrolled.vadjustment();
        // A neighbour that already matches is left alone; setting it anyway
        // would emit `value-changed` on every frame of a touchpad scroll for
        // nothing.
        if (adjustment.value() - value).abs() > 0.5 {
            adjustment.set_value(value);
        }
    }
}

/// Name of the wheel-ease controller, so a horizontal swipe can leave it
/// alone while it silences the hour grid's own scroll controllers.
const SMOOTH_SCROLL_NAME: &str = "calix-smooth-scroll";
const GRID_SCROLL_CAPTURE: &str = "calix-grid-scroll-capture";
const GRID_SCROLL_BUBBLE: &str = "calix-grid-scroll-bubble";

/// Stops a two-finger week swipe from also scrolling — and then being
/// swallowed by — the hour grid.
///
/// The grid's scrolled window listens in the capture phase. The first
/// vertical crumb of a sideways swipe latches it, and from then on it eats
/// the gesture, so the week stutters and the hours jump. This runs on the
/// carousel, which is visited first, and for a gesture the carousel is
/// taking it turns those controllers off before they see the event.
fn install_hour_grid_swipe_guard(carousel: &adw::Carousel) {
    let controller = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    let locked = Rc::new(Cell::new(None));
    let blocked = Rc::new(Cell::new(false));
    // Bumped when a new gesture starts, so a re-enable queued by the previous
    // one cannot land in the middle of this one.
    let generation = Rc::new(Cell::new(0u64));

    controller.connect_scroll_begin(clone!(
        #[strong]
        locked,
        #[strong]
        blocked,
        #[strong]
        generation,
        move |controller| {
            generation.set(generation.get().wrapping_add(1));
            locked.set(None);
            set_hour_grids_blocked(controller, &blocked, false);
        }
    ));
    controller.connect_scroll(clone!(
        #[strong]
        locked,
        #[strong]
        blocked,
        move |controller, dx, dy| {
            if !scroll_is_touchpad(controller) {
                return glib::Propagation::Proceed;
            }
            let decision = lock_touchpad_axis(locked.get(), dx, dy);
            locked.set(decision);
            set_hour_grids_blocked(controller, &blocked, decision == Some(true));
            glib::Propagation::Proceed
        }
    ));
    controller.connect_scroll_end(clone!(
        #[strong]
        locked,
        #[strong]
        blocked,
        #[strong]
        generation,
        move |controller| {
            locked.set(None);
            // This fires while the stop event is still walking down the
            // widget tree. Turning the hour grid back on here lets it swallow
            // that stop, and the carousel never hears that the swipe ended.
            // Wait until the event has finished, and skip it if another
            // gesture has already begun.
            let started = generation.get();
            let blocked = blocked.clone();
            let generation = generation.clone();
            let carousel = controller.widget();
            glib::idle_add_local_once(move || {
                if generation.get() != started {
                    return;
                }
                let Some(carousel) = carousel.and_downcast::<adw::Carousel>() else {
                    return;
                };
                if !blocked.replace(false) {
                    return;
                }
                let mut child = carousel.first_child();
                while let Some(page) = child {
                    child = page.next_sibling();
                    let Some(scrolled) = timed_grid_of(&page) else {
                        continue;
                    };
                    retune_hour_grid_scroll(&scrolled, false);
                }
            });
        }
    ));
    carousel.add_controller(controller);
}

/// A touchpad stream, as opposed to a mouse wheel. The wheel already has its
/// own split: vertical detents ease the hour grid, and Shift pages the week.
fn scroll_is_touchpad(controller: &gtk::EventControllerScroll) -> bool {
    controller.unit() != gdk::ScrollUnit::Wheel
        && controller
            .current_event_device()
            .is_some_and(|device| device.source() == gdk::InputSource::Touchpad)
}

/// Turns the hour grids' own scroll controllers off or back on. The flag
/// skips the walk when nothing changed; a swipe delivers an event per frame.
fn set_hour_grids_blocked(
    controller: &impl IsA<gtk::EventController>,
    blocked_flag: &Cell<bool>,
    blocked: bool,
) {
    if blocked_flag.replace(blocked) == blocked {
        return;
    }
    let Some(carousel) = controller.widget().and_downcast::<adw::Carousel>() else {
        return;
    };
    let mut child = carousel.first_child();
    while let Some(page) = child {
        child = page.next_sibling();
        let Some(scrolled) = timed_grid_of(&page) else {
            continue;
        };
        retune_hour_grid_scroll(&scrolled, blocked);
    }
}

/// Silences one hour grid's scroll controllers, or hands them back. The
/// wheel-ease controller is left in place: it ignores touchpad input.
fn retune_hour_grid_scroll(scrolled: &gtk::ScrolledWindow, blocked: bool) {
    let controllers = scrolled.observe_controllers();
    for index in 0..controllers.n_items() {
        let Some(controller) = controllers
            .item(index)
            .and_then(|item| item.downcast::<gtk::EventControllerScroll>().ok())
        else {
            continue;
        };
        let role = match controller.name().as_deref() {
            Some(SMOOTH_SCROLL_NAME) => continue,
            Some(GRID_SCROLL_CAPTURE) => GRID_SCROLL_CAPTURE,
            Some(GRID_SCROLL_BUBBLE) => GRID_SCROLL_BUBBLE,
            _ => match controller.propagation_phase() {
                gtk::PropagationPhase::Capture => {
                    controller.set_name(Some(GRID_SCROLL_CAPTURE));
                    GRID_SCROLL_CAPTURE
                }
                gtk::PropagationPhase::Bubble => {
                    controller.set_name(Some(GRID_SCROLL_BUBBLE));
                    GRID_SCROLL_BUBBLE
                }
                _ => continue,
            },
        };
        controller.set_propagation_phase(if blocked {
            gtk::PropagationPhase::None
        } else if role == GRID_SCROLL_CAPTURE {
            gtk::PropagationPhase::Capture
        } else {
            gtk::PropagationPhase::Bubble
        });
    }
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
            let target = match calendar.provider.as_deref() {
                Some("google") => match (
                    ui.config.borrow().google.clone(),
                    calendar.token_key,
                    calendar.google_calendar_id,
                ) {
                    (Some(config), Some(token_key), Some(google_calendar_id)) => {
                        event_dialog::CreateTarget::Google {
                            calendar_id: calendar.id,
                            name: calendar.name,
                            config,
                            token_key,
                            google_calendar_id,
                        }
                    }
                    _ => event_dialog::CreateTarget::Unavailable {
                        calendar_id: calendar.id,
                        name: calendar.name,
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
                            name: calendar.name,
                            base_url,
                            username,
                            token_key,
                            calendar_href,
                        }
                    }
                    _ => event_dialog::CreateTarget::Unavailable {
                        calendar_id: calendar.id,
                        name: calendar.name,
                        error: "CalDAV calendar is missing sync metadata".to_string(),
                    },
                },
                _ => event_dialog::CreateTarget::Local {
                    calendar_id: calendar.id,
                    name: calendar.name,
                },
            };
            event_dialog::TargetChoice { target, visible }
        })
        .collect()
}

fn move_handler(ui: &Rc<Ui>, events: Vec<Event>) -> MoveFn {
    let ui = Rc::downgrade(ui);
    Rc::new(
        move |kind, event_id, target_date, target_time, source_day| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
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
fn paste_target(selected: Option<Slot>, anchored: NaiveDate) -> Slot {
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
fn cut_refusal(event: &Event, series_instance: bool) -> Option<&'static str> {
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
fn pasted_draft(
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

/// Toast text for a completed Add. The account is stored before its first sync
/// runs, so a sync failure reports as an added account whose calendars are
/// still empty — not as a failed connection.
fn add_summary(outcome: &Result<SyncOutcome, String>, display_name: &str, noun: &str) -> String {
    match outcome {
        Ok(outcome) => outcome.added_summary(display_name, noun),
        Err(error) => sync::added_but_not_synced(display_name, first_line(error)),
    }
}

/// Points the one Refresh control at what is actually happening. Called
/// whenever a sync starts or ends, whichever way it ended.
/// Toasts the result of a sync. A failure that needs the user — an expired
/// sign-in, a changed password — stays up until dismissed and carries a button
/// to the Accounts dialog, where Update sign-in lives; a toast that faded after
/// five seconds while nobody was at the machine told them nothing.
fn announce_sync(ui: &Rc<Ui>, message: &str, needs_the_user: bool) {
    let toast = plain_toast(message);
    if needs_the_user {
        toast.set_timeout(0);
        toast.set_button_label(Some("Accounts"));
        toast.connect_button_clicked(clone!(
            #[weak]
            ui,
            move |_| open_manage_accounts_dialog(&ui)
        ));
    }
    ui.toast_overlay.add_toast(toast);
}

fn update_refresh_affordance(ui: &Rc<Ui>) {
    let busy = ui.activity.any_sync_in_flight();
    ui.refresh_accounts_button.set_sensitive(!busy);
    ui.refresh_accounts_button.set_tooltip_text(Some(if busy {
        "Refreshing connected accounts…"
    } else {
        "Refresh all connected accounts"
    }));
}

fn has_accounts(ui: &Rc<Ui>, provider: Provider) -> bool {
    ui.store
        .accounts_for_provider(provider.key)
        .map(|accounts| !accounts.is_empty())
        .unwrap_or(false)
}

/// A completed Add. The account row and its secret are written before the
/// initial sync runs, so `outcome` carries that sync's failure separately: the
/// account exists either way, and reporting the whole Add as failed would hide
/// it.
struct GoogleAddResult {
    display_name: String,
    outcome: Result<SyncOutcome, String>,
}

/// A failed Add, and whether the saved OAuth client is the likely cause — in
/// which case the toast offers the dialog that edits it, since nothing else
/// on screen leads back there once a client has been saved.
struct GoogleAddError {
    message: String,
    client_suspect: bool,
}

impl From<String> for GoogleAddError {
    fn from(message: String) -> Self {
        GoogleAddError {
            message,
            client_suspect: false,
        }
    }
}

/// Runs the interactive OAuth flow for a Google account, identifies the
/// signed-in account from its primary calendar, saves that account-specific
/// refresh token, and immediately performs an initial sync.
///
/// `expected_account` is set when this is the account center's "Update
/// sign-in": whoever signs in must be the account whose row was clicked, or
/// nothing is written. Signing in as somebody else there used to quietly
/// create a second account instead of updating the one the user picked.
fn add_google_account(ui: &Rc<Ui>, expected_account: Option<String>) {
    let Some(google_config) = ui.config.borrow().google.clone() else {
        ui.toast_overlay.add_toast(plain_toast(
            "Add a Google OAuth client to ~/.config/calix/config.toml first — see the README",
        ));
        return;
    };

    // The browser takes over from here and this window keeps no dialog of its
    // own, so the guard and the toast are the only things telling the user a
    // sign-in is already under way.
    if !ui.activity.start_sign_in() {
        ui.toast_overlay.add_toast(plain_toast(
            "A Google sign-in is already open in your browser",
        ));
        return;
    }
    ui.toast_overlay
        .add_toast(plain_toast("Opening your browser to sign in to Google…"));

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<GoogleAddResult, GoogleAddError> {
            let tokens = google::oauth::sign_in(&google_config).map_err(|e| GoogleAddError {
                message: e.to_string(),
                client_suspect: e.points_at_client(),
            })?;
            let (provider_account_id, display_name) =
                google::sync::account_identity(&tokens.access_token)?;
            // Checked before anything is written, so a mismatch costs nothing
            // but the message.
            if let Some(expected) = &expected_account
                && expected != &provider_account_id
            {
                return Err(format!(
                    "Signed in as {provider_account_id}, but this was an update for {expected}. \
                     Nothing was changed — use Connect an account to add {provider_account_id}."
                )
                .into());
            }
            let token_key = google::oauth::token_key(&provider_account_id);
            let store = Store::open().map_err(|e| e.to_string())?;
            // Secret first: a row whose credential failed to save is an account
            // that can never sync, while an unreferenced secret is inert and is
            // overwritten by the next attempt.
            google::oauth::save_refresh_token(&token_key, &tokens.refresh_token)
                .map_err(|e| e.to_string())?;
            let account_id = store
                .upsert_google_account(&provider_account_id, &display_name, &token_key)
                .map_err(|e| e.to_string())?;
            let outcome = google::sync::sync_account(&tokens.access_token, &store, account_id);
            record_sync_result(&store, account_id, &display_name, &outcome);
            Ok(GoogleAddResult {
                display_name,
                outcome,
            })
        })();
        let _ = tx.send(result);
    });

    glib::timeout_add_local(
        Duration::from_millis(200),
        clone!(
            #[strong]
            ui,
            move || {
                let mut client_suspect = false;
                let message = match rx.try_recv() {
                    Ok(Ok(result)) => {
                        ui.reset_calendar_sidebar();
                        ui.reset_keeping_scroll();
                        add_summary(&result.outcome, &result.display_name, "calendar")
                    }
                    Ok(Err(error)) => {
                        client_suspect = error.client_suspect;
                        format!("Google connect failed: {}", first_line(&error.message))
                    }
                    Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    // The worker can only have panicked; say so rather than
                    // leaving the sign-in looking like it is still going.
                    Err(mpsc::TryRecvError::Disconnected) => {
                        "The Google sign-in stopped unexpectedly. Try again.".to_string()
                    }
                };
                ui.activity.finish_sign_in();
                let toast = plain_toast(&message);
                if client_suspect {
                    // Weak: the toast is held by the overlay `ui` owns.
                    let weak_ui = Rc::downgrade(&ui);
                    toast.set_button_label(Some("Edit client"));
                    toast.connect_button_clicked(move |_| {
                        if let Some(ui) = weak_ui.upgrade() {
                            open_google_setup_help(&ui);
                        }
                    });
                }
                ui.toast_overlay.add_toast(toast);
                glib::ControlFlow::Break
            }
        ),
    );
}

/// A completed Add — see [`GoogleAddResult`] for why the initial sync's/// A completed Add — see [`GoogleAddResult`] for why the initial sync's
/// failure travels separately from the Add's.
struct CaldavAddResult {
    display_name: String,
    outcome: Result<SyncOutcome, String>,
}

fn chooser_row(title: &str, subtitle: &str, action: impl Fn() + 'static) -> adw::ActionRow {
    chooser_row_labeled(title, subtitle, "Connect", action)
}

fn chooser_row_labeled(
    title: &str,
    subtitle: &str,
    label: &str,
    action: impl Fn() + 'static,
) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .activatable(true)
        .build();
    let button = gtk::Button::builder()
        .label(label)
        .valign(gtk::Align::Center)
        .build();
    row.add_suffix(&button);
    row.set_activatable_widget(Some(&button));
    button.connect_clicked(move |_| action());
    row
}

fn open_account_chooser(ui: &Rc<Ui>, welcome: bool) {
    let dialog = adw::Dialog::builder()
        .title(if welcome {
            "Welcome to Calix"
        } else {
            "Connect an account"
        })
        .content_width(500)
        .build();
    let close_button = gtk::Button::with_label("Close");
    let header = adw::HeaderBar::new();
    if !welcome {
        header.pack_start(&close_button);
    }
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);

    if welcome {
        let intro = gtk::Label::new(Some(
            "Connect a calendar account to see and edit its events here. You can also keep using Calix with local calendars only.",
        ));
        intro.set_wrap(true);
        intro.set_xalign(0.0);
        content.append(&intro);
    }

    let group = adw::PreferencesGroup::builder()
        .title("Choose a service")
        .build();
    // `dialog` is captured weakly throughout: each row's button lives inside
    // the dialog, so holding it strongly here made a cycle the dialog could
    // never be freed from. It is alive for as long as it is presented, which
    // is the only time a row can be activated.
    group.add(&chooser_row(
        "Google Calendar",
        if ui.config.borrow().google.is_some() {
            "Sign in securely in your web browser"
        } else {
            "Advanced setup required before browser sign-in"
        },
        clone!(
            #[strong]
            ui,
            #[weak]
            dialog,
            move || {
                dialog.close();
                if ui.config.borrow().google.is_none() {
                    open_google_setup_help(&ui);
                    return;
                }
                add_google_account(&ui, None);
            }
        ),
    ));
    // Once a client is saved, Connect goes straight to the browser, so this is
    // the way back to a client ID or secret that was typed wrong.
    if ui.config.borrow().google.is_some() {
        group.add(&chooser_row_labeled(
            "Google OAuth client",
            "Change the client ID or secret Calix signs in with",
            "Edit",
            clone!(
                #[strong]
                ui,
                #[weak]
                dialog,
                move || {
                    dialog.close();
                    open_google_setup_help(&ui);
                }
            ),
        ));
    }
    group.add(&chooser_row(
        "Apple iCloud",
        "Use an app-specific password from your Apple Account",
        clone!(
            #[strong]
            ui,
            #[weak]
            dialog,
            move || {
                dialog.close();
                open_icloud_account_dialog(&ui, None);
            }
        ),
    ));
    group.add(&chooser_row(
        "Fastmail",
        "Connect calendars using your Fastmail app password",
        clone!(
            #[strong]
            ui,
            #[weak]
            dialog,
            move || {
                dialog.close();
                open_caldav_account_dialog(
                    &ui,
                    "Fastmail",
                    Some("https://caldav.fastmail.com"),
                    None,
                );
            }
        ),
    ));
    group.add(&chooser_row(
        "Nextcloud",
        "Enter the address of your Nextcloud server",
        clone!(
            #[strong]
            ui,
            #[weak]
            dialog,
            move || {
                dialog.close();
                open_caldav_account_dialog(&ui, "Nextcloud", None, None);
            }
        ),
    ));
    group.add(&chooser_row(
        "Other calendar server",
        "Advanced: connect a CalDAV-compatible service",
        clone!(
            #[strong]
            ui,
            #[weak]
            dialog,
            move || {
                dialog.close();
                open_caldav_account_dialog(&ui, "Other calendar server", None, None);
            }
        ),
    ));
    group.add(&chooser_row(
        "Subscribe to a calendar",
        "Paste a public .ics or webcal link. Events stay read-only.",
        clone!(
            #[strong]
            ui,
            #[weak]
            dialog,
            move || {
                dialog.close();
                open_subscription_dialog(&ui);
            }
        ),
    ));
    content.append(&group);
    let privacy = gtk::Label::new(Some(
        "Passwords and sign-in tokens are stored in your system keyring. Calendar events are cached on this computer.",
    ));
    privacy.set_wrap(true);
    privacy.set_xalign(0.0);
    privacy.add_css_class("dim-label");
    content.append(&privacy);
    if welcome {
        let local_only = gtk::Button::with_label("Continue with local calendar");
        local_only.set_halign(gtk::Align::Center);
        local_only.connect_clicked(clone!(
            #[weak]
            dialog,
            move |_| {
                dialog.close();
            }
        ));
        content.append(&local_only);
    }

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&content));
    dialog.set_child(Some(&toolbar));
    close_button.connect_clicked(clone!(
        #[weak]
        dialog,
        move |_| {
            dialog.close();
        }
    ));
    dialog.present(Some(&ui.carousel));
}

fn open_google_setup_help(ui: &Rc<Ui>) {
    let dialog = adw::Dialog::builder()
        .title("Set up Google Calendar")
        .content_width(480)
        .build();
    let close = gtk::Button::with_label("Close");
    let header = adw::HeaderBar::new();
    header.pack_start(&close);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);
    let explanation = gtk::Label::new(Some(
        "Google requires this development build to use your own OAuth app credentials. This is an advanced, one-time setup in Google Cloud.",
    ));
    explanation.set_wrap(true);
    explanation.set_xalign(0.0);
    content.append(&explanation);
    if let Some(error) = ui.config.borrow().load_error.as_deref() {
        let error_group = adw::PreferencesGroup::builder()
            .title("Configuration needs attention")
            .description(error)
            .build();
        content.append(&error_group);
    }
    let steps = gtk::Label::new(Some(
        "1. Create a Desktop app OAuth client and enable Google Calendar API.\n\
         2. Paste the client ID and client secret below.\n\
         3. Save and continue to sign in with Google.",
    ));
    steps.set_wrap(true);
    steps.set_xalign(0.0);
    content.append(&steps);
    let credentials = adw::PreferencesGroup::builder()
        .title("Google OAuth client")
        .description("Saved only in ~/.config/calix/config.toml with owner-only permissions")
        .build();
    let client_id = adw::EntryRow::builder().title("Client ID").build();
    let client_secret = adw::PasswordEntryRow::builder()
        .title("Client secret")
        .build();
    if let Some(existing) = ui.config.borrow().google.as_ref() {
        client_id.set_text(&existing.client_id);
        client_secret.set_text(&existing.client_secret);
    }
    credentials.add(&client_id);
    credentials.add(&client_secret);
    content.append(&credentials);
    let save_error = gtk::Label::new(None);
    save_error.add_css_class("error");
    save_error.set_wrap(true);
    save_error.set_xalign(0.0);
    save_error.set_visible(false);
    content.append(&save_error);
    let save = gtk::Button::with_label("Save and sign in");
    save.add_css_class("suggested-action");
    save.set_halign(gtk::Align::Start);
    content.append(&save);
    let warning = gtk::Label::new(Some(
        "An OAuth app left in Google's Testing mode expires its sign-ins every seven days; publish it to Production in the Google Cloud Console to stop that.",
    ));
    warning.set_wrap(true);
    warning.set_xalign(0.0);
    warning.add_css_class("dim-label");
    content.append(&warning);
    content.append(
        &gtk::LinkButton::builder()
            .label("Open the complete Google setup guide")
            .uri("https://github.com/ianswope/calix#connecting-google-calendar")
            .halign(gtk::Align::Start)
            .build(),
    );
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&content));
    dialog.set_child(Some(&toolbar));
    close.connect_clicked(clone!(
        #[weak]
        dialog,
        move |_| {
            dialog.close();
        }
    ));
    save.connect_clicked(clone!(
        #[strong]
        ui,
        #[weak]
        dialog,
        #[weak]
        client_id,
        #[weak]
        client_secret,
        #[weak]
        save_error,
        move |_| match Config::save_google(&client_id.text(), &client_secret.text()) {
            Ok(config) => {
                *ui.config.borrow_mut() = config;
                dialog.close();
                add_google_account(&ui, None);
            }
            Err(error) => {
                save_error.set_label(&error);
                save_error.set_visible(true);
            }
        }
    ));
    dialog.present(Some(&ui.carousel));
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

/// Forgets `account`: its keyring credential when it has one, then its events,
/// calendars, and row. Local only — nothing is deleted at the provider or at a
/// subscribed link, so adding the same account later brings it back.
fn disconnect_account(store: &Store, account: &store::Account) -> Result<(), String> {
    // Clear the credential first. If this fails the account stays listed, which
    // is the recoverable order: a leftover row can be removed again, whereas a
    // secret orphaned by a deleted row has no UI left to reach it. A
    // subscription has no secret; asking the keyring for one would fail and
    // leave the calendar stuck in the list.
    if Provider::from_key(&account.provider).is_none_or(Provider::stores_a_secret) {
        match account.provider.as_str() {
            "google" => google::oauth::delete_refresh_token(&account.token_key)
                .map_err(|e| format!("couldn't remove the saved sign-in: {e}"))?,
            _ => icloud::credentials::delete_password(&account.token_key)
                .map_err(|e| format!("couldn't remove the saved password: {e}"))?,
        }
    }
    store
        .delete_account(account.id)
        .map_err(|e| format!("couldn't remove the account: {e}"))
}

/// Lists every connected account with a Remove button. Removal asks for
/// confirmation first, since it drops the account's cached events.
fn open_manage_accounts_dialog(ui: &Rc<Ui>) {
    let dialog = adw::Dialog::builder()
        .title("Accounts")
        .content_width(460)
        .build();

    let close_button = gtk::Button::with_label("Close");
    let header = adw::HeaderBar::new();
    header.pack_start(&close_button);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);

    let behavior = adw::PreferencesGroup::builder()
        .title("Background behavior")
        .build();
    let background_alerts = adw::SwitchRow::builder()
        .title("Start Calix when you sign in")
        .subtitle("Keep calendar sync and event alerts working after the window is closed")
        .active(crate::autostart::enabled())
        .build();
    let reverting_background_alerts = Rc::new(Cell::new(false));
    background_alerts.connect_active_notify(clone!(
        #[strong]
        ui,
        #[strong]
        reverting_background_alerts,
        move |row| {
            if reverting_background_alerts.replace(false) {
                return;
            }
            if let Err(error) = crate::autostart::set_enabled(row.is_active()) {
                reverting_background_alerts.set(true);
                // The portal can answer with a different bit than the switch
                // asked for. Show that answer, which is also the previous
                // position when nothing was saved.
                row.set_active(crate::autostart::enabled());
                ui.toast_overlay.add_toast(plain_toast(&format!(
                    "Could not update background startup: {error}"
                )));
            }
        }
    ));
    behavior.add(&background_alerts);
    content.append(&behavior);

    let accounts = ui.store.all_accounts().unwrap_or_default();
    if accounts.is_empty() {
        let empty = gtk::Label::new(Some(
            "No online accounts are connected. Choose Connect an account to get started.",
        ));
        empty.set_wrap(true);
        empty.set_xalign(0.0);
        empty.add_css_class("dim-label");
        content.append(&empty);
    } else {
        let group = adw::PreferencesGroup::new();
        for account in accounts {
            let calendar_count = ui
                .store
                .calendars_for_account(account.id)
                .map(|c| c.len())
                .unwrap_or(0);
            let provider_label = friendly_account_provider(&account);
            let sync_status = account_sync_status(&account);
            let subtitle = format!(
                "{} · {} calendar{} · {}",
                provider_label,
                calendar_count,
                if calendar_count == 1 { "" } else { "s" },
                sync_status,
            );
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&account.display_name))
                .subtitle(glib::markup_escape_text(&subtitle))
                .build();
            row.set_title_lines(1);
            row.set_subtitle_lines(1);

            let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let retry_button = gtk::Button::builder()
                .icon_name("view-refresh-symbolic")
                .tooltip_text("Refresh this provider's connected accounts")
                .valign(gtk::Align::Center)
                .build();
            retry_button.connect_clicked(clone!(
                #[strong]
                ui,
                #[strong]
                account,
                move |_| retry_account_provider(&ui, &account)
            ));
            actions.append(&retry_button);
            // A subscription has no password to replace. Offering the button
            // would open a dialog that cannot update it.
            if account.provider != provider::WEBCAL.key {
                let update_button = gtk::Button::builder()
                    .label(if account.provider == "google" {
                        "Update sign-in"
                    } else {
                        "Update password"
                    })
                    .valign(gtk::Align::Center)
                    .build();
                update_button.connect_clicked(clone!(
                    #[strong]
                    ui,
                    #[strong]
                    account,
                    #[weak]
                    dialog,
                    move |_| {
                        dialog.close();
                        update_account_credentials(&ui, &account);
                    }
                ));
                actions.append(&update_button);
            }
            let remove_button = gtk::Button::builder()
                .icon_name("edit-delete-symbolic")
                .tooltip_text("Disconnect account")
                .valign(gtk::Align::Center)
                .css_classes(["destructive-action"])
                .build();
            remove_button.connect_clicked(clone!(
                #[strong]
                ui,
                #[weak]
                dialog,
                move |_| {
                    confirm_disconnect_account(&ui, &dialog, &account);
                }
            ));
            actions.append(&remove_button);
            row.add_suffix(&actions);
            group.add(&row);
        }
        content.append(&group);
    }

    let note = gtk::Label::new(Some(
        "Removing an account deletes its cached events from this computer only. A saved \
         sign-in or password is forgotten when the account had one. Nothing is changed on \
         the service or at a subscribed link, so you can add it back at any time.",
    ));
    note.set_wrap(true);
    note.set_xalign(0.0);
    note.add_css_class("dim-label");
    content.append(&note);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&content));
    dialog.set_child(Some(&toolbar_view));

    close_button.connect_clicked(clone!(
        #[weak]
        dialog,
        move |_| {
            dialog.close();
        }
    ));

    dialog.present(Some(&ui.carousel));
}

fn friendly_account_provider(account: &store::Account) -> String {
    match account.provider.as_str() {
        "google" => "Google Calendar".to_string(),
        "icloud" => "Apple iCloud".to_string(),
        "webcal" => "Subscribed calendar".to_string(),
        "caldav" => {
            let host = account
                .server_url
                .as_deref()
                .map(host_label)
                .unwrap_or_default();
            if host.contains("fastmail") {
                "Fastmail".to_string()
            } else if host.contains("nextcloud") {
                "Nextcloud".to_string()
            } else if host.is_empty() {
                "Calendar server".to_string()
            } else {
                format!("Calendar server · {host}")
            }
        }
        other => Provider::label_for_key(other).to_string(),
    }
}

fn account_sync_status(account: &store::Account) -> String {
    if let Some(error) = account.last_sync_error.as_deref() {
        return format!("Needs attention: {}", first_line(error));
    }
    let Some(timestamp) = account.last_sync_at.as_deref() else {
        return "Waiting for first sync".to_string();
    };
    let Ok(timestamp) = DateTime::parse_from_rfc3339(timestamp) else {
        // A row we can't read the time out of is a row with something wrong in
        // it; "Synced automatically" read as a clean bill of health.
        return "Last sync time unreadable".to_string();
    };
    let local = timestamp.with_timezone(&Local);
    format!(
        "Last updated {}",
        locale::updated_stamp(local.date_naive(), &locale::format_time(local.time()))
    )
}

fn sync_account_with_health(
    store: &Store,
    account: &store::Account,
    sync: impl FnOnce() -> Result<SyncOutcome, String>,
) -> Result<SyncOutcome, String> {
    let before = store.sync_revision();
    let result = sync();
    let changed = store.sync_revision() != before;
    record_sync_result(store, account.id, &account.label(), &result);
    match result {
        Ok(mut outcome) => {
            outcome.changed |= changed;
            Ok(outcome)
        }
        // Earlier calendars may have committed before a later one failed.
        // Keep both the failure and the refresh request in the merged result.
        Err(error) if changed => {
            eprintln!("calix: failed to sync account {}: {error}", account.label());
            let mut outcome = SyncOutcome {
                changed: true,
                ..SyncOutcome::default()
            };
            outcome.record_account_failure(account.label(), error);
            Ok(outcome)
        }
        Err(error) => Err(error),
    }
}

fn record_sync_result(
    store: &Store,
    account_id: i64,
    account_label: &str,
    result: &Result<SyncOutcome, String>,
) {
    let error = match &result {
        Ok(outcome) => outcome.failure_note(),
        Err(error) => Some(error.clone()),
    };
    if let Err(record_error) = store.record_account_sync(account_id, error.as_deref()) {
        eprintln!(
            "calix: could not record sync status for {}: {record_error}",
            account_label
        );
    }
}

fn retry_account_provider(ui: &Rc<Ui>, account: &store::Account) {
    // Sync is provider-wide in the current backend. Say so in the tooltip, but
    // route the action from the affected account so recovery is discoverable.
    match account.provider.as_str() {
        "google" => sync_google_accounts(ui, false),
        "icloud" => sync_icloud_accounts(ui, false),
        "caldav" => sync_caldav_accounts(ui, false),
        "webcal" => sync_webcal_accounts(ui, false),
        _ => ui.toast_overlay.add_toast(plain_toast(
            "This account type cannot be refreshed by this version of Calix",
        )),
    }
}

fn update_account_credentials(ui: &Rc<Ui>, account: &store::Account) {
    match account.provider.as_str() {
        "google" => add_google_account(ui, Some(account.provider_account_id.clone())),
        "icloud" => open_icloud_account_dialog(ui, Some(&account.provider_account_id)),
        "caldav" => {
            open_caldav_account_dialog(
                ui,
                &friendly_account_provider(account),
                account.server_url.as_deref(),
                Some(&account.provider_account_id),
            );
        }
        _ => ui.toast_overlay.add_toast(plain_toast(
            "This account type cannot be updated by this version of Calix",
        )),
    }
}

/// Confirms before disconnecting, naming what is and isn't affected.
fn confirm_disconnect_account(ui: &Rc<Ui>, parent: &adw::Dialog, account: &store::Account) {
    let alert = adw::AlertDialog::builder()
        .heading(format!("Remove {}?", account.display_name))
        .body(Provider::removal_body_for(&account.provider))
        .build();
    alert.add_response("cancel", "Cancel");
    alert.add_response("remove", "Remove");
    alert.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
    alert.set_default_response(Some("cancel"));
    alert.set_close_response("cancel");

    alert.connect_response(
        None,
        clone!(
            #[strong]
            ui,
            #[strong]
            account,
            #[weak]
            parent,
            move |_, response| {
                if response != "remove" {
                    return;
                }
                match disconnect_account(&ui.store, &account) {
                    Ok(()) => {
                        ui.toast_overlay
                            .add_toast(plain_toast(&format!("Removed {}", account.display_name)));
                        ui.reset_calendar_sidebar();
                        ui.reset_keeping_scroll();
                        parent.close();
                        // Reopen so the list reflects the removal and more
                        // accounts can be removed without re-navigating.
                        // The account center can be reopened from the sidebar;
                        // avoid retaining stale sync controls in this callback.
                    }
                    Err(error) => {
                        ui.toast_overlay.add_toast(plain_toast(&error));
                    }
                }
            }
        ),
    );

    alert.present(Some(parent));
}

fn open_icloud_account_dialog(ui: &Rc<Ui>, apple_id_hint: Option<&str>) {
    let dialog = adw::Dialog::builder()
        .title("Apple iCloud")
        .content_width(420)
        .build();

    let cancel_button = gtk::Button::with_label("Cancel");
    let connect_button = gtk::Button::builder()
        .label("Connect")
        .css_classes(["suggested-action"])
        .build();

    let header = adw::HeaderBar::new();
    header.pack_start(&cancel_button);
    header.pack_end(&connect_button);

    let apple_id_row = adw::EntryRow::builder()
        .title("Apple Account Email")
        .build();
    if let Some(apple_id) = apple_id_hint {
        apple_id_row.set_text(apple_id);
    }
    let password_row = adw::PasswordEntryRow::builder()
        .title("App-Specific Password")
        .build();

    let group = adw::PreferencesGroup::new();
    group.add(&apple_id_row);
    group.add(&password_row);

    // Spelled out as steps rather than one line of prose: the password is
    // usually generated on a phone while this dialog sits on the desktop, so
    // the instructions have to survive being read from across the room.
    let note = gtk::Label::new(Some(
        "iCloud needs an app-specific password — not your Apple Account password.\n\
         1. Open Apple Account settings below and sign in.\n\
         2. Under Sign-In and Security, choose App-Specific Passwords.\n\
         3. Generate one for Calix and paste it here.",
    ));
    // `set_wrap` alone isn't enough: a wrapping GtkLabel still requests its
    // full natural width, so a long line silently widens the dialog past the
    // 420px it asked for. Capping the character width is what makes it
    // actually wrap instead.
    const PROSE_WIDTH_CHARS: i32 = 44;

    note.set_wrap(true);
    note.set_max_width_chars(PROSE_WIDTH_CHARS);
    note.set_xalign(0.0);
    note.add_css_class("dim-label");

    let link_button = gtk::LinkButton::builder()
        .label("Open Apple Account settings")
        .uri(icloud::APP_PASSWORD_URL)
        .halign(gtk::Align::Start)
        .build();

    // Hint, not a gate: it appears while the field doesn't look like Apple's
    // format, but never blocks Connect. See `normalize_app_password`.
    let hint_label = gtk::Label::new(None);
    hint_label.set_wrap(true);
    hint_label.set_max_width_chars(PROSE_WIDTH_CHARS);
    hint_label.set_xalign(0.0);
    hint_label.add_css_class("dim-label");
    hint_label.set_visible(false);

    let error_label = gtk::Label::new(None);
    error_label.set_wrap(true);
    error_label.set_max_width_chars(PROSE_WIDTH_CHARS);
    error_label.set_xalign(0.0);
    error_label.add_css_class("error");
    error_label.set_visible(false);

    password_row.connect_changed(clone!(
        #[weak]
        hint_label,
        move |row| {
            let text = row.text();
            let unrecognized =
                !text.trim().is_empty() && icloud::normalize_app_password(&text).is_none();
            hint_label.set_label(
                "That doesn't look like an app-specific password — Apple's are \
                 sixteen letters, shown like abcd-efgh-ijkl-mnop. Connecting will \
                 still try it.",
            );
            hint_label.set_visible(unrecognized);
        }
    ));

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);
    content.append(&group);
    content.append(&hint_label);
    content.append(&error_label);
    content.append(&note);
    content.append(&link_button);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&content));
    dialog.set_child(Some(&toolbar_view));

    cancel_button.connect_clicked(clone!(
        #[weak]
        dialog,
        move |_| {
            dialog.close();
        }
    ));

    connect_button.connect_clicked(clone!(
        #[strong]
        ui,
        #[weak]
        dialog,
        #[weak]
        error_label,
        // Weak: a button's own click handler holding the button is a cycle
        // that keeps the dialog it sits in alive after it closes.
        #[weak]
        connect_button,
        move |_| {
            let apple_id = apple_id_row.text().trim().to_string();
            let typed = password_row.text().to_string();
            if apple_id.is_empty() || typed.trim().is_empty() {
                // Previously a silent `return`, which read as a dead button.
                error_label
                    .set_label("Enter your Apple Account email and an app-specific password.");
                error_label.set_visible(true);
                return;
            }
            error_label.set_visible(false);
            // Send the canonical form when we recognize one, and the raw input
            // when we don't — an unfamiliar format is still worth attempting.
            let app_password =
                icloud::normalize_app_password(&typed).unwrap_or_else(|| typed.trim().to_string());
            add_icloud_account(
                &ui,
                &dialog,
                &error_label,
                &connect_button,
                apple_id,
                app_password,
            );
        }
    ));

    dialog.present(Some(&ui.carousel));
}

/// Connects an iCloud account, keeping `dialog` open until it succeeds.
///
/// The dialog used to close on click, before the network attempt: a mistyped
/// password then threw away both fields and reported itself as a toast over an
/// empty screen, so correcting a single character meant retyping everything.
/// Holding it open until the credentials actually verify makes a failed attempt
/// cost one edit.
fn add_icloud_account(
    ui: &Rc<Ui>,
    dialog: &adw::Dialog,
    error_label: &gtk::Label,
    connect_button: &gtk::Button,
    apple_id: String,
    app_password: String,
) {
    connect_button.set_sensitive(false);
    connect_button.set_label("Connecting…");

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<CaldavAddResult, String> {
            let credentials = caldav::Credentials {
                base_url: icloud::ICLOUD_CALDAV_ROOT.to_string(),
                username: apple_id.clone(),
                password: app_password,
            };
            caldav::discover_calendars(&credentials)?;

            let token_key = icloud::credentials::token_key(&apple_id);
            let store = Store::open().map_err(|e| e.to_string())?;
            // Secret before row — see the Google flow.
            icloud::credentials::save_app_password(&token_key, &credentials.password)
                .map_err(|e| e.to_string())?;
            let account_id = store
                .upsert_icloud_account(&apple_id, &apple_id, &token_key)
                .map_err(|e| e.to_string())?;
            let outcome = caldav::sync_account(&credentials, &store, account_id);
            record_sync_result(&store, account_id, &apple_id, &outcome);
            Ok(CaldavAddResult {
                display_name: apple_id,
                outcome,
            })
        })();
        let _ = tx.send(result);
    });

    glib::timeout_add_local(
        Duration::from_millis(200),
        clone!(
            #[strong]
            ui,
            #[strong]
            dialog,
            #[strong]
            error_label,
            #[strong]
            connect_button,
            move || {
                let restore = || {
                    connect_button.set_label("Connect");
                    connect_button.set_sensitive(true);
                };
                match rx.try_recv() {
                    Ok(Ok(result)) => {
                        ui.toast_overlay.add_toast(plain_toast(&add_summary(
                            &result.outcome,
                            &result.display_name,
                            "iCloud calendar",
                        )));
                        restore();
                        dialog.close();
                        ui.reset_calendar_sidebar();
                        ui.reset_keeping_scroll();
                        glib::ControlFlow::Break
                    }
                    Ok(Err(error)) => {
                        // Inline, with the dialog still up and both fields
                        // intact, rather than a toast over an empty screen.
                        error_label.set_label(first_line(&error));
                        error_label.set_visible(true);
                        restore();
                        glib::ControlFlow::Break
                    }
                    Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        error_label
                            .set_label("The connection attempt stopped unexpectedly. Try again.");
                        error_label.set_visible(true);
                        restore();
                        glib::ControlFlow::Break
                    }
                }
            }
        ),
    );
}

/// Syncs every connected Google account. The network work runs on a
/// background thread; the thread opens its own SQLite connection because
/// `Store` wraps a `rusqlite::Connection`, which is not `Send`.
/// Fires a quiet background sync for every provider that has a connected
/// account and isn't already syncing. Shared by the launch pass and the
/// periodic re-sync timer. A disabled sync button marks a provider whose sync
/// is still in flight, so it's skipped rather than stacking a second request.
fn sync_connected_accounts(ui: &Rc<Ui>) {
    sync_connected_accounts_mode(ui, true);
}

fn sync_connected_accounts_with_reporting(ui: &Rc<Ui>) {
    if ui
        .store
        .all_accounts()
        .is_ok_and(|accounts| accounts.is_empty())
    {
        ui.toast_overlay.add_toast(plain_toast(
            "Connect an account before refreshing online calendars",
        ));
        return;
    }
    sync_connected_accounts_mode(ui, false);
}

fn sync_connected_accounts_mode(ui: &Rc<Ui>, quiet: bool) {
    // A provider already mid-sync is skipped rather than queued behind itself;
    // `run_account_sync` refuses a second one anyway, but skipping here keeps an
    // automatic pass from toasting about it.
    type SyncFn = fn(&Rc<Ui>, bool);
    let providers: [(Provider, SyncFn); 4] = [
        (provider::GOOGLE, sync_google_accounts),
        (provider::ICLOUD, sync_icloud_accounts),
        (provider::CALDAV, sync_caldav_accounts),
        (provider::WEBCAL, sync_webcal_accounts),
    ];
    for (provider, sync) in providers {
        if !ui.activity.is_syncing(provider) && has_accounts(ui, provider) {
            sync(ui, quiet);
        }
    }
}

/// The shared half of every sync: claim the provider, run `load_and_sync` on a
/// worker thread, poll for its result, then report and release the claim.
///
/// `quiet` suppresses the success toast (errors are always surfaced) so
/// automatic launch/periodic syncs don't nag; manual clicks pass `false`.
/// `load_and_sync` returns how many accounts it tried along with the outcome —
/// it runs off the main thread, so it opens its own `Store`.
fn run_account_sync<F>(ui: &Rc<Ui>, quiet: bool, provider: Provider, load_and_sync: F)
where
    F: FnOnce() -> Result<(usize, SyncOutcome), String> + Send + 'static,
{
    // One sync per provider at a time: two would race each other's writes and
    // double every toast.
    if !ui.activity.start_sync(provider) {
        return;
    }
    update_refresh_affordance(ui);

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(load_and_sync());
    });

    glib::timeout_add_local(
        Duration::from_millis(200),
        clone!(
            #[strong]
            ui,
            move || {
                let outcome = match rx.try_recv() {
                    Ok(result) => result,
                    Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    // The worker died without sending — it can only have
                    // panicked. Say so rather than quietly going idle again:
                    // nothing synced, and the log line is the only trace the
                    // panic leaves.
                    Err(mpsc::TryRecvError::Disconnected) => {
                        let message = provider.sync_failed("it stopped unexpectedly");
                        eprintln!("calix: {message}");
                        ui.toast_overlay.add_toast(plain_toast(&message));
                        ui.activity.finish_sync(provider);
                        update_refresh_affordance(&ui);
                        return glib::ControlFlow::Break;
                    }
                };

                match outcome {
                    Ok((account_count, outcome)) => {
                        let last_reported = ui.activity.last_reported(provider);
                        if outcome.is_news(quiet, last_reported.as_deref()) {
                            announce_sync(
                                &ui,
                                &outcome.synced_summary(provider.calendar_noun, account_count),
                                // An account that never ran — a sign-in to
                                // renew, a password to update — is something
                                // only the user can put right.
                                !outcome.failed_accounts.is_empty(),
                            );
                        }
                        ui.activity
                            .set_last_reported(provider, outcome.failure_note());
                        if ui.activity.queue_sync_refresh(outcome.changed) {
                            glib::timeout_add_local_once(
                                Duration::from_millis(100),
                                clone!(
                                    #[weak]
                                    ui,
                                    move || {
                                        ui.activity.finish_sync_refresh();
                                        ui.reset_calendar_sidebar();
                                        ui.reset_keeping_scroll();
                                    }
                                ),
                            );
                        }
                    }
                    Err(error) => {
                        eprintln!("calix: {}", provider.sync_failed(&error));
                        let message = provider.sync_failed(first_line(&error));
                        let last_reported = ui.activity.last_reported(provider);
                        if sync::failure_is_news(quiet, Some(&message), last_reported.as_deref()) {
                            announce_sync(&ui, &message, false);
                        }
                        ui.activity.set_last_reported(provider, Some(message));
                    }
                }

                ui.activity.finish_sync(provider);
                update_refresh_affordance(&ui);
                glib::ControlFlow::Break
            }
        ),
    );
}

fn sync_google_accounts(ui: &Rc<Ui>, quiet: bool) {
    let Some(google_config) = ui.config.borrow().google.clone() else {
        ui.toast_overlay.add_toast(plain_toast(
            "Add a Google OAuth client to ~/.config/calix/config.toml first — see the README",
        ));
        return;
    };

    run_account_sync(ui, quiet, provider::GOOGLE, move || {
        let store = Store::open().map_err(|e| e.to_string())?;
        let mut accounts = store.google_accounts().map_err(|e| e.to_string())?;
        // A token saved before accounts were per-account gets adopted here, so
        // an upgrade doesn't look like a disconnected account.
        if accounts.is_empty()
            && let Some(token) =
                google::oauth::get_access_token(&google_config, google::oauth::legacy_token_key())
                    .map_err(|e| e.to_string())?
        {
            let (provider_account_id, display_name) = google::sync::account_identity(&token)?;
            let token_key = google::oauth::token_key(&provider_account_id);
            google::oauth::copy_refresh_token(google::oauth::legacy_token_key(), &token_key)
                .map_err(|e| e.to_string())?;
            store
                .upsert_google_account(&provider_account_id, &display_name, &token_key)
                .map_err(|e| e.to_string())?;
            accounts = store.google_accounts().map_err(|e| e.to_string())?;
        }
        if accounts.is_empty() {
            return Err(provider::GOOGLE.none_connected());
        }

        let account_count = accounts.len();
        let outcome = sync::sync_accounts(
            &accounts,
            |account| account.label(),
            |account| {
                sync_account_with_health(&store, account, || {
                    // `AuthError` already words this as "open Accounts and
                    // choose Update sign-in"; it used to be patched here too.
                    let token = google::oauth::get_access_token(&google_config, &account.token_key)
                        .map_err(|e| e.to_string())?
                        .ok_or("no saved sign-in — open Accounts and choose Update sign-in")?;
                    google::sync::sync_account(&token, &store, account.id)
                })
            },
        );
        Ok((account_count, outcome))
    });
}

fn sync_icloud_accounts(ui: &Rc<Ui>, quiet: bool) {
    run_account_sync(ui, quiet, provider::ICLOUD, || {
        let store = Store::open().map_err(|e| e.to_string())?;
        let accounts = store.icloud_accounts().map_err(|e| e.to_string())?;
        if accounts.is_empty() {
            return Err(provider::ICLOUD.none_connected());
        }

        let account_count = accounts.len();
        let outcome = sync::sync_accounts(
            &accounts,
            |account| account.label(),
            |account| {
                sync_account_with_health(&store, account, || {
                    let app_password = icloud::credentials::app_password(&account.token_key)
                        .map_err(|e| e.to_string())?
                        .ok_or(
                            "no saved app-specific password — open Accounts and choose Update password",
                        )?;
                    let credentials = caldav::Credentials {
                        base_url: icloud::ICLOUD_CALDAV_ROOT.to_string(),
                        username: account.provider_account_id.clone(),
                        password: app_password,
                    };
                    caldav::sync_account(&credentials, &store, account.id)
                })
            },
        );
        Ok((account_count, outcome))
    });
}

fn open_caldav_account_dialog(
    ui: &Rc<Ui>,
    service_name: &str,
    server_hint: Option<&str>,
    username_hint: Option<&str>,
) {
    let dialog = adw::Dialog::builder()
        .title(format!("Connect {service_name}"))
        .content_width(440)
        .build();

    let cancel_button = gtk::Button::with_label("Cancel");
    let connect_button = gtk::Button::builder()
        .label("Connect")
        .css_classes(["suggested-action"])
        .build();

    let header = adw::HeaderBar::new();
    header.pack_start(&cancel_button);
    header.pack_end(&connect_button);

    let server_row = adw::EntryRow::builder().title("Server URL").build();
    let username_row = adw::EntryRow::builder().title("Username").build();
    let password_row = adw::PasswordEntryRow::builder().title("Password").build();
    let http_row = adw::SwitchRow::builder()
        .title("Allow unencrypted HTTP")
        .subtitle("Sends your password in cleartext — only for trusted local networks")
        .build();

    if let Some(server) = server_hint {
        server_row.set_text(server);
    }
    if let Some(username) = username_hint {
        username_row.set_text(username);
    }

    let group = adw::PreferencesGroup::builder()
        .title("Connection details")
        .description(if service_name == "Other calendar server" {
            "Advanced: use the CalDAV address supplied by your calendar provider"
        } else {
            "Your password is saved securely in the system keyring"
        })
        .build();
    let has_fixed_server = server_hint.is_some();
    if !has_fixed_server {
        group.add(&server_row);
    }
    group.add(&username_row);
    group.add(&password_row);
    if !has_fixed_server {
        group.add(&http_row);
    }

    let note = gtk::Label::new(Some(
        "Many calendar services require an app password from their security \
         settings instead of your normal sign-in password.",
    ));
    // Capped for the same reason as the iCloud dialog: wrapping alone still
    // lets a long line widen the dialog. This one now carries server error
    // text, which can be arbitrarily long.
    const PROSE_WIDTH_CHARS: i32 = 44;

    note.set_wrap(true);
    note.set_max_width_chars(PROSE_WIDTH_CHARS);
    note.set_xalign(0.0);
    note.add_css_class("dim-label");

    let error_label = gtk::Label::new(None);
    error_label.add_css_class("error");
    error_label.set_xalign(0.0);
    error_label.set_wrap(true);
    error_label.set_max_width_chars(PROSE_WIDTH_CHARS);
    error_label.set_visible(false);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);
    content.append(&group);
    content.append(&note);
    content.append(&error_label);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&content));
    dialog.set_child(Some(&toolbar_view));

    cancel_button.connect_clicked(clone!(
        #[weak]
        dialog,
        move |_| {
            dialog.close();
        }
    ));

    connect_button.connect_clicked(clone!(
        #[strong]
        ui,
        #[weak]
        dialog,
        #[weak]
        error_label,
        // Weak, as in the iCloud dialog: the button must not pin its dialog.
        #[weak]
        connect_button,
        move |_| {
            let server_url = server_row.text().trim().to_string();
            let username = username_row.text().trim().to_string();
            let password = password_row.text().to_string();
            if server_url.is_empty() || username.is_empty() || password.is_empty() {
                error_label.set_label("Server URL, username, and password are all required.");
                error_label.set_visible(true);
                return;
            }
            if !(server_url.starts_with("http://") || server_url.starts_with("https://")) {
                error_label.set_label("The server URL must start with http:// or https://.");
                error_label.set_visible(true);
                return;
            }
            let server_url = match caldav::canonical_base_url(&server_url) {
                Ok(url) => url,
                Err(message) => {
                    error_label.set_label(&message);
                    error_label.set_visible(true);
                    return;
                }
            };
            if server_url.starts_with("http://") && !http_row.is_active() {
                error_label.set_label(
                    "This server uses unencrypted HTTP, which would expose your \
                     password to the network. Use an https:// URL, or enable \
                     “Allow unencrypted HTTP” for a trusted local network.",
                );
                error_label.set_visible(true);
                return;
            }
            error_label.set_visible(false);
            add_caldav_account(
                &ui,
                &dialog,
                &error_label,
                &connect_button,
                server_url,
                username,
                password,
            );
        }
    ));

    dialog.present(Some(&ui.carousel));
}

/// Connects a generic CalDAV account, keeping `dialog` open until it succeeds.
/// Same reasoning as [`add_icloud_account`]: a rejected password should cost
/// one edit, not a full retype of server, username, and password.
///
/// Unlike iCloud there's no format to normalize against — every provider
/// issues its own shape — so the password is passed through untouched rather
/// than trimmed, since a server password may legitimately end in a space.
fn add_caldav_account(
    ui: &Rc<Ui>,
    dialog: &adw::Dialog,
    error_label: &gtk::Label,
    connect_button: &gtk::Button,
    server_url: String,
    username: String,
    password: String,
) {
    connect_button.set_sensitive(false);
    connect_button.set_label("Connecting…");

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<CaldavAddResult, String> {
            let credentials = caldav::Credentials {
                base_url: server_url.clone(),
                username: username.clone(),
                password,
            };
            // Verify the credentials and reachability before persisting.
            caldav::discover_calendars(&credentials)?;

            let token_key = icloud::credentials::caldav_token_key(&server_url, &username);
            let store = Store::open().map_err(|e| e.to_string())?;
            let display_name = format!("{username} ({})", host_label(&server_url));
            // Secret before row — see the Google flow.
            icloud::credentials::save_app_password(&token_key, &credentials.password)
                .map_err(|e| e.to_string())?;
            let account_id = store
                .upsert_caldav_account(&username, &server_url, &display_name, &token_key)
                .map_err(|e| e.to_string())?;
            let outcome = caldav::sync_account(&credentials, &store, account_id);
            record_sync_result(&store, account_id, &display_name, &outcome);
            Ok(CaldavAddResult {
                display_name,
                outcome,
            })
        })();
        let _ = tx.send(result);
    });

    glib::timeout_add_local(
        Duration::from_millis(200),
        clone!(
            #[strong]
            ui,
            #[strong]
            dialog,
            #[strong]
            error_label,
            #[strong]
            connect_button,
            move || {
                let restore = || {
                    connect_button.set_label("Connect");
                    connect_button.set_sensitive(true);
                };
                match rx.try_recv() {
                    Ok(Ok(result)) => {
                        ui.toast_overlay.add_toast(plain_toast(&add_summary(
                            &result.outcome,
                            &result.display_name,
                            "calendar",
                        )));
                        restore();
                        dialog.close();
                        ui.reset_calendar_sidebar();
                        ui.reset_keeping_scroll();
                        glib::ControlFlow::Break
                    }
                    Ok(Err(error)) => {
                        error_label.set_label(first_line(&error));
                        error_label.set_visible(true);
                        restore();
                        glib::ControlFlow::Break
                    }
                    Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        error_label
                            .set_label("The connection attempt stopped unexpectedly. Try again.");
                        error_label.set_visible(true);
                        restore();
                        glib::ControlFlow::Break
                    }
                }
            }
        ),
    );
}

fn sync_caldav_accounts(ui: &Rc<Ui>, quiet: bool) {
    run_account_sync(ui, quiet, provider::CALDAV, || {
        let store = Store::open().map_err(|e| e.to_string())?;
        let accounts = store.caldav_accounts().map_err(|e| e.to_string())?;
        if accounts.is_empty() {
            return Err(provider::CALDAV.none_connected());
        }

        let account_count = accounts.len();
        let outcome = sync::sync_accounts(
            &accounts,
            |account| account.label(),
            |account| {
                sync_account_with_health(&store, account, || {
                    let base_url = account
                        .server_url
                        .clone()
                        .ok_or("no server address — remove and re-add the account")?;
                    let password = icloud::credentials::app_password(&account.token_key)
                        .map_err(|e| e.to_string())?
                        .ok_or("no saved password — open Accounts and choose Update password")?;
                    let credentials = caldav::Credentials {
                        base_url,
                        username: account.provider_account_id.clone(),
                        password,
                    };
                    caldav::sync_account(&credentials, &store, account.id)
                })
            },
        );
        Ok((account_count, outcome))
    });
}

fn sync_webcal_accounts(ui: &Rc<Ui>, quiet: bool) {
    run_account_sync(ui, quiet, provider::WEBCAL, || {
        let store = Store::open().map_err(|e| e.to_string())?;
        let accounts = store
            .accounts_for_provider(provider::WEBCAL.key)
            .map_err(|e| e.to_string())?;
        if accounts.is_empty() {
            return Err(provider::WEBCAL.none_connected());
        }

        let account_count = accounts.len();
        let outcome = sync::sync_accounts(
            &accounts,
            |account| account.label(),
            |account| {
                sync_account_with_health(&store, account, || {
                    subscription::sync_account(&store, account)
                })
            },
        );
        Ok((account_count, outcome))
    });
}

fn open_subscription_dialog(ui: &Rc<Ui>) {
    let dialog = adw::Dialog::builder()
        .title("Subscribe to a calendar")
        .content_width(440)
        .build();

    let cancel_button = gtk::Button::with_label("Cancel");
    let subscribe_button = gtk::Button::builder()
        .label("Subscribe")
        .css_classes(["suggested-action"])
        .build();

    let header = adw::HeaderBar::new();
    header.pack_start(&cancel_button);
    header.pack_end(&subscribe_button);

    let link_row = adw::EntryRow::builder().title("Calendar link").build();
    let name_row = adw::EntryRow::builder().title("Name").build();
    let group = adw::PreferencesGroup::builder()
        .title("Public calendar")
        .description(
            "Paste an https, http, or webcal address. Leave the name blank to use the \
             one in the file. Events stay read-only.",
        )
        .build();
    group.add(&link_row);
    group.add(&name_row);

    const PROSE_WIDTH_CHARS: i32 = 44;
    let error_label = gtk::Label::new(None);
    error_label.add_css_class("error");
    error_label.set_xalign(0.0);
    error_label.set_wrap(true);
    error_label.set_max_width_chars(PROSE_WIDTH_CHARS);
    error_label.set_visible(false);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);
    content.append(&group);
    content.append(&error_label);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&content));
    dialog.set_child(Some(&toolbar_view));

    cancel_button.connect_clicked(clone!(
        #[weak]
        dialog,
        move |_| {
            dialog.close();
        }
    ));

    subscribe_button.connect_clicked(clone!(
        #[strong]
        ui,
        #[weak]
        dialog,
        #[weak]
        error_label,
        // Weak, as in the CalDAV dialog: the button must not pin its dialog.
        #[weak]
        subscribe_button,
        move |_| {
            let url = match subscription::feed_url(&link_row.text()) {
                Ok(url) => url,
                Err(message) => {
                    error_label.set_label(&message);
                    error_label.set_visible(true);
                    return;
                }
            };
            error_label.set_visible(false);
            add_subscription(
                &ui,
                &dialog,
                &error_label,
                &subscribe_button,
                url,
                name_row.text().to_string(),
            );
        }
    ));

    dialog.present(Some(&ui.carousel));
}

/// Downloads one public calendar and stores it. The account row is written
/// only after the body parses as a calendar, so a dead link or an HTML page
/// leaves nothing behind. The same link again updates the name in place.
fn add_subscription(
    ui: &Rc<Ui>,
    dialog: &adw::Dialog,
    error_label: &gtk::Label,
    subscribe_button: &gtk::Button,
    url: String,
    typed_name: String,
) {
    subscribe_button.set_sensitive(false);
    subscribe_button.set_label("Subscribing…");

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<SubscriptionAddResult, String> {
            let body = subscription::fetch_document(&url)?;
            let document = subscription::parse_document(&url, &body)?;
            let display_name =
                subscription::display_name(&typed_name, document.name.as_deref(), &url);
            let store = Store::open().map_err(|e| e.to_string())?;
            let account_id = store
                .upsert_webcal_account(&url, &display_name)
                .map_err(|e| e.to_string())?;
            let outcome =
                subscription::apply_document(&store, account_id, &url, &display_name, &document);
            record_sync_result(&store, account_id, &display_name, &outcome);
            Ok(SubscriptionAddResult {
                display_name,
                outcome,
            })
        })();
        let _ = tx.send(result);
    });

    glib::timeout_add_local(
        Duration::from_millis(200),
        clone!(
            #[strong]
            ui,
            #[strong]
            dialog,
            #[strong]
            error_label,
            #[strong]
            subscribe_button,
            move || {
                let restore = || {
                    subscribe_button.set_label("Subscribe");
                    subscribe_button.set_sensitive(true);
                };
                match rx.try_recv() {
                    Ok(Ok(result)) => {
                        ui.toast_overlay.add_toast(plain_toast(&add_summary(
                            &result.outcome,
                            &result.display_name,
                            "calendar",
                        )));
                        restore();
                        dialog.close();
                        ui.reset_calendar_sidebar();
                        ui.reset_keeping_scroll();
                        glib::ControlFlow::Break
                    }
                    Ok(Err(error)) => {
                        error_label.set_label(first_line(&error));
                        error_label.set_visible(true);
                        restore();
                        glib::ControlFlow::Break
                    }
                    Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        error_label
                            .set_label("The subscription attempt stopped unexpectedly. Try again.");
                        error_label.set_visible(true);
                        restore();
                        glib::ControlFlow::Break
                    }
                }
            }
        ),
    );
}

/// A completed subscribe. The account row exists even when applying the
/// document fails, so the toast reports that separately.
struct SubscriptionAddResult {
    display_name: String,
    outcome: Result<SyncOutcome, String>,
}

/// Host portion of a server URL, for a compact account label; falls back to
/// the raw string if it doesn't parse.
fn host_label(server_url: &str) -> String {
    url::Url::parse(server_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| server_url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn unchanged_syncs_do_not_queue_a_refresh() {
        assert!(!AccountActivity::default().queue_sync_refresh(false));
    }

    #[test]
    fn a_subscribed_account_is_named_as_a_subscribed_calendar() {
        let account = store::Account {
            id: 1,
            provider: "webcal".into(),
            provider_account_id: "https://example.com/a.ics".into(),
            display_name: "Holidays".into(),
            token_key: "webcal:https://example.com/a.ics".into(),
            server_url: Some("https://example.com/a.ics".into()),
            last_sync_at: None,
            last_sync_error: None,
        };
        assert_eq!(friendly_account_provider(&account), "Subscribed calendar");
    }

    #[test]
    fn nearby_sync_changes_share_one_refresh_without_waiting_for_slow_providers() {
        let activity = AccountActivity::default();
        activity.start_sync(provider::CALDAV);
        assert!(activity.queue_sync_refresh(true));
        assert!(!activity.queue_sync_refresh(true));
        assert!(!activity.queue_sync_refresh(false));
        activity.finish_sync_refresh();
        assert!(activity.queue_sync_refresh(true));
    }

    fn sync_account_fixture() -> (Store, store::Account) {
        let store = Store::open_in_memory().unwrap();
        store
            .upsert_google_account("test", "Test", "test-key")
            .unwrap();
        let account = store.google_accounts().unwrap().remove(0);
        (store, account)
    }

    #[test]
    fn unchanged_sync_health_does_not_require_a_calendar_refresh() {
        let (store, account) = sync_account_fixture();
        let outcome =
            sync_account_with_health(&store, &account, || Ok(SyncOutcome::default())).unwrap();
        assert!(!outcome.changed);
        assert!(store.google_accounts().unwrap()[0].last_sync_at.is_some());
    }

    #[test]
    fn committed_sync_changes_require_a_refresh_even_if_the_account_later_fails() {
        for fails in [false, true] {
            let (store, account) = sync_account_fixture();
            let result = sync_account_with_health(&store, &account, || {
                store
                    .sync_batch(|| {
                        store.upsert_google_calendar(account.id, "remote", "Work", "#123456", true)
                    })
                    .unwrap();
                if fails {
                    Err("later calendar failed".to_string())
                } else {
                    Ok(SyncOutcome::default())
                }
            });
            let outcome = result.expect("committed changes must reach the UI even on failure");
            assert!(outcome.changed);
            assert_eq!(!outcome.failed_accounts.is_empty(), fails);
            assert_eq!(
                store.google_accounts().unwrap()[0]
                    .last_sync_error
                    .is_some(),
                fails
            );
        }
    }

    #[test]
    fn a_second_sync_of_one_provider_is_refused_while_the_first_is_in_flight() {
        let activity = AccountActivity::default();

        assert!(activity.start_sync(provider::GOOGLE));
        assert!(activity.is_syncing(provider::GOOGLE));
        assert!(!activity.start_sync(provider::GOOGLE));

        activity.finish_sync(provider::GOOGLE);
        assert!(!activity.is_syncing(provider::GOOGLE));
        assert!(activity.start_sync(provider::GOOGLE));
    }

    #[test]
    fn one_provider_syncing_leaves_the_others_free_to_start() {
        let activity = AccountActivity::default();

        assert!(activity.start_sync(provider::GOOGLE));
        assert!(activity.start_sync(provider::ICLOUD));

        activity.finish_sync(provider::GOOGLE);
        assert!(!activity.is_syncing(provider::GOOGLE));
        assert!(activity.is_syncing(provider::ICLOUD));
    }

    #[test]
    fn the_refresh_control_stays_busy_until_the_last_sync_finishes() {
        let activity = AccountActivity::default();
        assert!(!activity.any_sync_in_flight());

        activity.start_sync(provider::GOOGLE);
        activity.start_sync(provider::CALDAV);
        activity.finish_sync(provider::GOOGLE);
        assert!(activity.any_sync_in_flight());

        activity.finish_sync(provider::CALDAV);
        assert!(!activity.any_sync_in_flight());
    }

    #[test]
    fn a_second_interactive_sign_in_is_refused_while_one_is_open() {
        let activity = AccountActivity::default();

        assert!(activity.start_sign_in());
        assert!(!activity.start_sign_in());

        activity.finish_sign_in();
        assert!(activity.start_sign_in());
    }

    #[test]
    fn a_live_session_is_reused_instead_of_starting_a_second_alert_loop() {
        assert_eq!(session_action(true), SessionAction::Reuse);
        assert_eq!(session_action(false), SessionAction::Build);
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

    use chrono::TimeZone;

    const CTRL: gdk::ModifierType = gdk::ModifierType::CONTROL_MASK;
    const NONE: gdk::ModifierType = gdk::ModifierType::empty();

    #[test]
    fn ctrl_and_a_digit_switches_view_in_the_order_the_toggles_read() {
        assert_eq!(
            key_command(gdk::Key::_1, CTRL),
            Some(KeyCommand::ViewYear),
            "Ctrl+1 should pick the leftmost toggle"
        );
        assert_eq!(key_command(gdk::Key::_2, CTRL), Some(KeyCommand::ViewMonth));
        assert_eq!(key_command(gdk::Key::_3, CTRL), Some(KeyCommand::ViewWeek));
        assert_eq!(key_command(gdk::Key::_4, CTRL), Some(KeyCommand::ViewDay));
    }

    #[test]
    fn the_keypad_digits_work_too() {
        assert_eq!(
            key_command(gdk::Key::KP_1, CTRL),
            Some(KeyCommand::ViewYear)
        );
        assert_eq!(
            key_command(gdk::Key::KP_2, CTRL),
            Some(KeyCommand::ViewMonth)
        );
        assert_eq!(
            key_command(gdk::Key::KP_3, CTRL),
            Some(KeyCommand::ViewWeek)
        );
        assert_eq!(key_command(gdk::Key::KP_4, CTRL), Some(KeyCommand::ViewDay));
    }

    #[test]
    fn ctrl_f_opens_search() {
        assert_eq!(key_command(gdk::Key::f, CTRL), Some(KeyCommand::Search));
    }

    #[test]
    fn ctrl_navigates_and_creates() {
        assert_eq!(key_command(gdk::Key::t, CTRL), Some(KeyCommand::Today));
        assert_eq!(key_command(gdk::Key::n, CTRL), Some(KeyCommand::NewEvent));
        assert_eq!(
            key_command(gdk::Key::Left, CTRL),
            Some(KeyCommand::Previous)
        );
        assert_eq!(key_command(gdk::Key::Right, CTRL), Some(KeyCommand::Next));
    }

    #[test]
    fn an_unmodified_key_is_left_for_whatever_has_focus() {
        // The controller lives on the window, so anything claimed here is
        // taken away from an event title being typed into.
        for key in [
            gdk::Key::_1,
            gdk::Key::t,
            gdk::Key::n,
            gdk::Key::Left,
            gdk::Key::Right,
        ] {
            assert_eq!(
                key_command(key, NONE),
                None,
                "an unmodified key must reach the focused widget"
            );
        }
    }

    #[test]
    fn ctrl_c_copies_the_selected_event_and_ctrl_v_pastes_it() {
        assert_eq!(key_command(gdk::Key::c, CTRL), Some(KeyCommand::CopyEvent));
        assert_eq!(key_command(gdk::Key::v, CTRL), Some(KeyCommand::PasteEvent));
        // Caps Lock rides along on an ordinary press and must not unbind them.
        assert_eq!(key_command(gdk::Key::C, CTRL), Some(KeyCommand::CopyEvent));
        assert_eq!(key_command(gdk::Key::V, CTRL), Some(KeyCommand::PasteEvent));
    }

    #[test]
    fn ctrl_x_cuts_and_escape_drops_the_selection() {
        assert_eq!(key_command(gdk::Key::x, CTRL), Some(KeyCommand::CutEvent));
        assert_eq!(key_command(gdk::Key::X, CTRL), Some(KeyCommand::CutEvent));
        // Escape is the one binding without Ctrl: nothing is being typed into
        // the grid, and every other Escape belongs to a popover or a dialog
        // that sees it first.
        assert_eq!(
            key_command(gdk::Key::Escape, gdk::ModifierType::empty()),
            Some(KeyCommand::ClearSelection)
        );
        assert_eq!(
            key_command(gdk::Key::Escape, gdk::ModifierType::LOCK_MASK),
            Some(KeyCommand::ClearSelection),
            "Caps Lock rides along and says nothing about intent"
        );
        // Escape with a real modifier belongs to some other binding.
        assert_eq!(key_command(gdk::Key::Escape, CTRL), None);
    }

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
    fn ctrl_z_undoes_and_the_two_usual_redo_chords_redo() {
        assert_eq!(key_command(gdk::Key::z, CTRL), Some(KeyCommand::Undo));
        assert_eq!(
            key_command(gdk::Key::Z, CTRL | gdk::ModifierType::SHIFT_MASK),
            Some(KeyCommand::Redo),
            "Ctrl+Shift+Z is the chord people arrive with"
        );
        assert_eq!(
            key_command(gdk::Key::y, CTRL),
            Some(KeyCommand::Redo),
            "and Ctrl+Y is the other one"
        );
    }

    #[test]
    fn caps_lock_does_not_turn_an_undo_into_a_redo() {
        // Lock produces the uppercase keyval with no Shift held, so reading the
        // case instead of the modifier would let a stuck lock key silently
        // reverse the command.
        assert_eq!(
            key_command(gdk::Key::Z, CTRL | gdk::ModifierType::LOCK_MASK),
            Some(KeyCommand::Undo)
        );
    }

    #[test]
    fn a_chord_carrying_alt_or_super_is_not_ours() {
        for extra in [gdk::ModifierType::ALT_MASK, gdk::ModifierType::SUPER_MASK] {
            assert_eq!(
                key_command(gdk::Key::_1, CTRL | extra),
                None,
                "Ctrl+Alt+1 and Ctrl+Super+1 belong to someone else"
            );
        }
    }

    #[test]
    fn caps_lock_does_not_break_a_shortcut() {
        // Lock rides along on ordinary presses and says nothing about intent.
        assert_eq!(
            key_command(gdk::Key::_1, CTRL | gdk::ModifierType::LOCK_MASK),
            Some(KeyCommand::ViewYear),
            "a stuck lock key must not disable the shortcut"
        );
        assert_eq!(
            key_command(gdk::Key::T, CTRL | gdk::ModifierType::SHIFT_MASK),
            Some(KeyCommand::Today),
            "Shift produces the uppercase keyval; it's the same chord"
        );
    }

    #[test]
    fn an_unbound_key_is_ignored() {
        assert_eq!(key_command(gdk::Key::_9, CTRL), None);
        assert_eq!(key_command(gdk::Key::k, CTRL), None);
    }

    fn local_midnight(year: i32, month: u32, day: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(year, month, day, 0, 0, 0)
            .single()
            .expect("unambiguous local midnight")
    }

    fn local_at(year: i32, month: u32, day: u32, hour: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(year, month, day, hour, 0, 0)
            .single()
            .expect("unambiguous local time")
    }

    #[test]
    fn a_dialog_on_screen_takes_every_shortcut_away_from_the_grid() {
        for key in [gdk::Key::x, gdk::Key::z, gdk::Key::v, gdk::Key::n] {
            assert!(grid_command(key, CTRL, false).is_some());
            assert_eq!(grid_command(key, CTRL, true), None);
        }
        assert_eq!(grid_command(gdk::Key::Escape, NONE, true), None);
    }

    #[test]
    fn a_selection_is_read_back_as_the_store_holds_it_now() {
        let clicked = test_event(local_at(2026, 7, 9, 9), local_at(2026, 7, 9, 10), false);
        let mut edited = test_event(local_at(2026, 7, 9, 14), local_at(2026, 7, 9, 15), false);
        edited.title = "Renamed".to_string();

        let current = current_selection(&clicked, Some(edited.clone())).unwrap();

        assert_eq!(current.title, "Renamed");
        assert_eq!(current.start, edited.start);
    }

    #[test]
    fn a_selection_whose_row_is_gone_is_no_selection() {
        let clicked = test_event(local_at(2026, 7, 9, 9), local_at(2026, 7, 9, 10), false);

        assert!(current_selection(&clicked, None).is_none());
    }

    #[test]
    fn a_selected_occurrence_of_a_local_series_keeps_its_own_day() {
        // A local series is one row; the row's start is the first occurrence.
        let mut clicked = test_event(local_at(2026, 7, 16, 9), local_at(2026, 7, 16, 10), false);
        clicked.recurrence = Some(crate::recurrence::Frequency::Weekly);
        let mut master = test_event(local_at(2026, 7, 9, 9), local_at(2026, 7, 9, 11), false);
        master.recurrence = Some(crate::recurrence::Frequency::Weekly);
        master.title = "Renamed".to_string();

        let current = current_selection(&clicked, Some(master)).unwrap();

        assert_eq!(current.title, "Renamed");
        assert_eq!(current.start, clicked.start);
        assert_eq!(current.end, local_at(2026, 7, 16, 11));
    }

    #[test]
    fn a_moved_occurrence_of_a_local_series_cannot_be_cut() {
        // Deleting an exception row puts the occurrence back on its original
        // slot — the opposite of a cut. The dialog writes a tombstone instead.
        let mut exception = test_event(local_at(2026, 7, 9, 9), local_at(2026, 7, 9, 10), false);
        exception.instance_of = Some(7);

        assert!(cut_refusal(&exception, false).is_some());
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

    fn test_event(start: DateTime<Local>, end: DateTime<Local>, all_day: bool) -> Event {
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

    /// One frame the carousel could present to the settle loop.
    fn frame(width: i32, position: f64) -> SettleFrame {
        SettleFrame {
            owns_carousel: true,
            page_attached: true,
            width,
            position,
            scrolled: false,
        }
    }

    #[test]
    fn rebuild_settle_waits_while_the_carousel_has_no_geometry() {
        // Screen blanked/locked or allocation pending: scrolling now would
        // silently park the carousel on page 0, the previous period.
        assert_eq!(settle_action(frame(0, 0.0)), SettleAction::Wait);
    }

    #[test]
    fn rebuild_settle_scrolls_until_parked_on_the_middle_page() {
        assert_eq!(settle_action(frame(800, 0.0)), SettleAction::Scroll);
    }

    #[test]
    fn rebuild_settle_finishes_once_parked_on_the_middle_page() {
        let landed = SettleFrame {
            scrolled: true,
            ..frame(800, 1.0)
        };
        assert_eq!(settle_action(landed), SettleAction::Done);
    }

    #[test]
    fn rebuild_settle_abandons_a_page_replaced_by_a_newer_rebuild() {
        let detached = SettleFrame {
            page_attached: false,
            scrolled: true,
            ..frame(800, 1.0)
        };
        assert_eq!(settle_action(detached), SettleAction::Abandon);
    }

    #[test]
    fn rebuild_settle_abandons_once_a_newer_rebuild_owns_the_carousel() {
        // The page can still be attached when a newer rebuild takes over, so
        // attachment alone isn't enough to notice being superseded.
        let superseded = SettleFrame {
            owns_carousel: false,
            scrolled: true,
            ..frame(800, 1.0)
        };
        assert_eq!(settle_action(superseded), SettleAction::Abandon);
    }

    #[test]
    fn rebuild_settle_scrolls_before_it_trusts_a_middle_page_reading() {
        // A rebuild that finds the carousel already reading 1.0 — a stale
        // position left over from the rebuild it replaced — must still issue
        // its own scroll. Trusting the reading is how a rebuild declared
        // itself finished without ever centering, leaving the previous
        // period on screen.
        assert_eq!(settle_action(frame(800, 1.0)), SettleAction::Scroll);
    }

    /// Runs the settle state machine over a scripted sequence of frames the
    /// way the tick callback does, so the *ordering* is testable without a
    /// display. The bug this fix targets was never in one decision; it was in
    /// which decision ran against which carousel state, and in whose rebuild
    /// got to clear the guard.
    struct SettleLoop {
        sync: Rc<Cell<CarouselSync>>,
        generation: u64,
        scrolled: bool,
        scrolls: usize,
        actions: Vec<SettleAction>,
    }

    impl SettleLoop {
        /// Begins a rebuild on `sync` and returns its settle loop.
        fn begin(sync: &Rc<Cell<CarouselSync>>) -> Self {
            let mut state = sync.get();
            let generation = state.begin_rebuild();
            sync.set(state);
            Self {
                sync: sync.clone(),
                generation,
                scrolled: false,
                scrolls: 0,
                actions: Vec::new(),
            }
        }

        /// Feeds one frame in, mirroring the real callback's side effects.
        /// Returns false once the loop has stopped.
        fn tick(&mut self, page_attached: bool, width: i32, position: f64) -> bool {
            let action = settle_action(SettleFrame {
                owns_carousel: self.sync.get().owns(self.generation),
                page_attached,
                width,
                position,
                scrolled: self.scrolled,
            });
            self.actions.push(action);
            match action {
                SettleAction::Scroll => {
                    self.scrolls += 1;
                    self.scrolled = true;
                    true
                }
                SettleAction::Wait => true,
                SettleAction::Done => {
                    let mut state = self.sync.get();
                    state.mark_settled(self.generation);
                    self.sync.set(state);
                    false
                }
                SettleAction::Abandon => false,
            }
        }

        /// Feeds `count` identical frames in, stopping early if the loop does.
        fn tick_n(&mut self, count: usize, width: i32, position: f64) {
            for _ in 0..count {
                if !self.tick(true, width, position) {
                    return;
                }
            }
        }
    }

    /// A carousel that centers on the frame after it's told to, which is how
    /// a healthy one behaves: the scroll lands, then the next frame reads 1.0.
    fn run_healthy_rebuild(sync: &Rc<Cell<CarouselSync>>) -> SettleLoop {
        let mut loop_ = SettleLoop::begin(sync);
        loop_.tick(true, 800, 0.0);
        loop_.tick(true, 800, MIDDLE_PAGE);
        loop_
    }

    #[test]
    fn nothing_is_settled_before_the_first_rebuild_lands() {
        // A fresh window must not read `page-changed` as a swipe: the
        // carousel is sitting at position 0 with no rebuild behind it.
        let sync = Rc::new(Cell::new(CarouselSync::default()));
        assert!(!sync.get().is_settled());

        let mut first = SettleLoop::begin(&sync);
        assert!(!sync.get().is_settled());

        // Frame clock stalled through startup — still not settled.
        first.tick_n(10, 0, 0.0);
        assert!(!sync.get().is_settled());
        assert!(first.actions.iter().all(|a| *a == SettleAction::Wait));

        // Frames start flowing: scroll, then confirm.
        first.tick(true, 800, 0.0);
        first.tick(true, 800, MIDDLE_PAGE);
        assert!(sync.get().is_settled());
        assert_eq!(first.scrolls, 1);
    }

    #[test]
    fn a_stalled_frame_clock_never_settles_a_rebuild() {
        // The blanked-screen / mid-resume case: a wall-clock timer would fire
        // here and hand the guard to a carousel still parked a period back.
        let sync = Rc::new(Cell::new(CarouselSync::default()));
        let mut rebuild = SettleLoop::begin(&sync);

        rebuild.tick_n(30, 0, 0.0);

        assert!(!sync.get().is_settled());
        assert_eq!(rebuild.scrolls, 0);
    }

    #[test]
    fn a_rebuild_inheriting_a_centered_position_still_scrolls_before_settling() {
        // Back-to-back navigation leaves position at 1.0 from the previous
        // rebuild. The new one must prove it centered its *own* pages.
        let sync = Rc::new(Cell::new(CarouselSync::default()));
        run_healthy_rebuild(&sync);

        let mut second = SettleLoop::begin(&sync);
        assert!(!sync.get().is_settled());

        assert!(second.tick(true, 800, MIDDLE_PAGE));
        assert_eq!(second.actions, vec![SettleAction::Scroll]);
        assert!(!sync.get().is_settled());

        second.tick(true, 800, MIDDLE_PAGE);
        assert!(sync.get().is_settled());
        assert_eq!(second.scrolls, 1);
    }

    #[test]
    fn a_superseded_rebuild_cannot_settle_the_carousel_for_a_newer_one() {
        // Two swipes in quick succession. The first rebuild's loop is still
        // running when the second claims the carousel; if the stale loop can
        // clear the guard, the next `page-changed` is read as a fresh swipe
        // and the period moves a second time. This is the bug a single
        // "rebuilding" boolean could not express.
        let sync = Rc::new(Cell::new(CarouselSync::default()));
        let mut first = SettleLoop::begin(&sync);
        first.tick(true, 800, 0.0);

        let second = SettleLoop::begin(&sync);

        // The first loop keeps running — its page is even still attached —
        // but it must not vouch for the carousel.
        assert!(
            !first.tick(true, 800, MIDDLE_PAGE),
            "a superseded loop must stop"
        );
        assert_eq!(first.actions.last(), Some(&SettleAction::Abandon));
        assert!(
            !sync.get().is_settled(),
            "the newer rebuild has not landed, so nothing is settled"
        );
        assert!(sync.get().owns(second.generation));
    }

    #[test]
    fn a_swipe_unsettles_the_carousel_until_its_recycle_has_landed() {
        // `advance` claims the carousel before recycling, so the `page-changed`
        // its own synchronous recentering emits — and anything else that lands
        // before the settle loop confirms the middle page — is ignored rather
        // than read as a second swipe.
        let sync = Rc::new(Cell::new(CarouselSync::default()));
        run_healthy_rebuild(&sync);
        assert!(sync.get().is_settled());

        let mut recycle = SettleLoop::begin(&sync);
        assert!(
            !sync.get().is_settled(),
            "a page-changed arriving mid-recycle must be ignored"
        );
        recycle.tick(true, 800, 0.0);
        recycle.tick(true, 800, MIDDLE_PAGE);

        assert!(sync.get().is_settled());
        assert_eq!(recycle.scrolls, 1);
    }

    #[test]
    fn a_late_settle_from_an_old_generation_is_ignored() {
        let mut sync = CarouselSync::default();
        let stale = sync.begin_rebuild();
        let current = sync.begin_rebuild();

        sync.mark_settled(stale);
        assert!(!sync.is_settled());

        sync.mark_settled(current);
        assert!(sync.is_settled());
    }

    #[test]
    fn a_new_rebuild_unsettles_the_carousel() {
        // Navigation must close the window in which `page-changed` is
        // trusted, immediately and synchronously.
        let sync = Rc::new(Cell::new(CarouselSync::default()));
        run_healthy_rebuild(&sync);
        assert!(sync.get().is_settled());

        let mut state = sync.get();
        state.begin_rebuild();
        sync.set(state);

        assert!(!sync.get().is_settled());
    }

    #[test]
    fn a_forward_step_drops_the_stale_previous_page() {
        // Swiping forward leaves [prev, cur, next] showing `next`. Only the now
        // two-periods-stale `prev` may be touched: rebuilding the page the user
        // is looking at is what makes a swipe flicker.
        assert_eq!(
            recycle_plan(1),
            RecyclePlan {
                drop_first: true,
                insert_first: false,
                // The stale previous page moves to the end, still full size.
                // A newly inserted page would be drawn over the week the swipe
                // just reached for the frame it is still size 0.
                reorder_to: -1
            }
        );
    }

    #[test]
    fn a_backward_step_drops_the_stale_next_page() {
        assert_eq!(
            recycle_plan(-1),
            RecyclePlan {
                drop_first: false,
                insert_first: true,
                reorder_to: 0
            }
        );
    }

    #[test]
    fn a_forward_reorder_clamps_onto_the_week_just_left() {
        // Three full-size pages, position 2, the first page moved to the end.
        // Its stale snap is 0, so the shift of -1 clamps onto page 0.
        assert_eq!(position_after_shift_clamp(2.0, -1.0, 0.0), 0.0);
    }

    #[test]
    fn a_backward_reorder_lands_on_the_week_just_reached() {
        // Position 0, the last page moved to the front. The new last child's
        // stale snap is 1 and the shift is +1, which lands on the middle page.
        assert_eq!(position_after_shift_clamp(0.0, 1.0, 1.0), 1.0);
    }

    /// Needs a display. GTK can be initialized once per process, so run it on
    /// its own rather than beside `gui_leaks`:
    ///
    /// ```sh
    /// cargo test reordering_forward -- --ignored --test-threads=1
    /// ```
    #[test]
    #[ignore]
    fn reordering_forward_parks_on_the_landed_page_before_the_next_paint() {
        adw::init().expect("GTK initializes");
        let window = gtk::Window::new();
        let carousel = adw::Carousel::new();
        carousel.set_hexpand(true);
        carousel.set_vexpand(true);
        for _ in 0..3 {
            let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
            page.set_hexpand(true);
            page.set_vexpand(true);
            carousel.append(&page);
        }
        window.set_child(Some(&carousel));
        window.set_default_size(600, 400);
        window.present();

        let context = glib::MainContext::default();
        for _ in 0..100 {
            if carousel.width() > 0 {
                break;
            }
            let _ = context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(carousel.width() > 0, "the carousel was never given a size");
        let landed = carousel.nth_page(2);
        carousel.scroll_to(&landed, false);
        for _ in 0..100 {
            if (carousel.position() - 2.0).abs() < 1e-4 {
                break;
            }
            let _ = context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            (carousel.position() - 2.0).abs() < 1e-4,
            "the swipe lands on the last page, position was {}",
            carousel.position()
        );

        let far = carousel.first_child().expect("the offscreen page");
        carousel.reorder(&far, -1);
        let middle = carousel
            .first_child()
            .and_then(|page| page.next_sibling())
            .expect("the landed page is the middle child after the reorder");
        // No main-loop turn between the reorder and this read. An idle
        // scroll would still be pending, and the clamped page would paint.
        park_after_reorder(&carousel, &middle);
        assert!(
            (carousel.position() - 1.0).abs() < 1e-4,
            "the landed page is showing before paint, position was {}",
            carousel.position()
        );
        window.close();
    }

    #[test]
    fn a_sideways_touchpad_swipe_belongs_to_the_week_not_the_hour_grid() {
        assert_eq!(touchpad_swipe_is_horizontal(-40.0, 2.0), Some(true));
        assert_eq!(touchpad_swipe_is_horizontal(40.0, -2.0), Some(true));
        // Exactly the tracker's factor: horizontal still wins.
        assert_eq!(touchpad_swipe_is_horizontal(1.2, 1.0), Some(true));
    }

    #[test]
    fn a_vertical_touchpad_swipe_stays_with_the_hour_grid() {
        assert_eq!(touchpad_swipe_is_horizontal(2.0, -40.0), Some(false));
        assert_eq!(touchpad_swipe_is_horizontal(-2.0, 40.0), Some(false));
        // Just short of the tracker's factor, so the carousel would reject it.
        assert_eq!(touchpad_swipe_is_horizontal(1.19, 1.0), Some(false));
    }

    #[test]
    fn a_touchpad_stop_does_not_decide_the_axis() {
        assert_eq!(touchpad_swipe_is_horizontal(0.0, 0.0), None);
    }

    #[test]
    fn the_first_real_sample_locks_the_swipe_axis() {
        assert_eq!(lock_touchpad_axis(None, -30.0, 1.0), Some(true));
        assert_eq!(lock_touchpad_axis(None, 1.0, -30.0), Some(false));
        // A stop before anything has moved leaves the gesture undecided.
        assert_eq!(lock_touchpad_axis(None, 0.0, 0.0), None);
    }

    #[test]
    fn later_samples_cannot_steal_a_week_swipe_back_to_the_hour_grid() {
        // The vertical crumb that arrives mid-swipe is what used to latch the
        // grid and eat the rest of the gesture.
        assert_eq!(lock_touchpad_axis(Some(true), 1.0, -40.0), Some(true));
        assert_eq!(lock_touchpad_axis(Some(true), 0.0, 0.0), Some(true));
    }

    #[test]
    fn later_samples_cannot_turn_an_hour_scroll_into_a_week_swipe() {
        assert_eq!(lock_touchpad_axis(Some(false), -40.0, 1.0), Some(false));
    }

    #[test]
    fn a_settled_week_refreshes_in_place_when_the_period_has_not_changed() {
        let date = NaiveDate::from_ymd_opt(2026, 10, 28).unwrap();
        let shown = Some(ShownPeriod {
            mode: ViewMode::Week,
            date,
        });
        assert_eq!(
            quiet_redraw(true, PAGES_PER_REBUILD, shown, ViewMode::Week, date),
            QuietRedraw::Refresh
        );
        assert_eq!(
            quiet_redraw(
                true,
                PAGES_PER_REBUILD,
                Some(ShownPeriod {
                    mode: ViewMode::Day,
                    date,
                }),
                ViewMode::Day,
                date,
            ),
            QuietRedraw::Refresh
        );
    }

    #[test]
    fn a_quiet_redraw_waits_while_a_swipe_is_still_landing() {
        let date = NaiveDate::from_ymd_opt(2026, 10, 28).unwrap();
        let shown = Some(ShownPeriod {
            mode: ViewMode::Week,
            date,
        });
        assert_eq!(
            quiet_redraw(false, PAGES_PER_REBUILD, shown, ViewMode::Week, date),
            QuietRedraw::Defer
        );
    }

    #[test]
    fn a_quiet_redraw_rebuilds_when_the_period_or_the_view_changed() {
        let date = NaiveDate::from_ymd_opt(2026, 10, 28).unwrap();
        let next = NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();
        let shown = Some(ShownPeriod {
            mode: ViewMode::Week,
            date,
        });
        assert_eq!(
            quiet_redraw(true, PAGES_PER_REBUILD, shown, ViewMode::Week, next),
            QuietRedraw::Rebuild
        );
        assert_eq!(
            quiet_redraw(true, PAGES_PER_REBUILD, shown, ViewMode::Day, date),
            QuietRedraw::Rebuild
        );
        // Month and year have no hour grid to refresh in place.
        assert_eq!(
            quiet_redraw(
                true,
                PAGES_PER_REBUILD,
                Some(ShownPeriod {
                    mode: ViewMode::Month,
                    date,
                }),
                ViewMode::Month,
                date,
            ),
            QuietRedraw::Rebuild
        );
        // A recycle that left the carousel short is not safe to treat as the
        // usual three pages.
        assert_eq!(
            quiet_redraw(true, 2, shown, ViewMode::Week, date),
            QuietRedraw::Rebuild
        );
        assert_eq!(
            quiet_redraw(true, PAGES_PER_REBUILD, None, ViewMode::Week, date),
            QuietRedraw::Rebuild
        );
    }

    #[test]
    fn only_the_outer_pages_are_read_as_swipes() {
        assert_eq!(swipe_delta(0), Some(-1));
        assert_eq!(swipe_delta(2), Some(1));
    }

    #[test]
    fn landing_on_the_middle_page_is_our_own_centering_not_a_swipe() {
        assert_eq!(swipe_delta(1), None);
    }

    #[test]
    fn a_step_back_animates_onto_the_first_page() {
        assert_eq!(step_target_index(-1), Some(0));
    }

    #[test]
    fn a_step_forward_animates_onto_the_last_page() {
        assert_eq!(step_target_index(1), Some(2));
    }

    #[test]
    fn a_step_of_more_than_one_period_has_no_page_to_animate_onto() {
        assert_eq!(step_target_index(0), None);
        assert_eq!(step_target_index(2), None);
        assert_eq!(step_target_index(-3), None);
    }

    #[test]
    fn a_step_lands_on_the_page_a_swipe_of_the_same_delta_would_report() {
        for delta in [-1, 1] {
            let index = step_target_index(delta).expect("a single period steps");
            assert_eq!(swipe_delta(index), Some(delta));
        }
    }
    #[test]
    fn a_press_on_a_parked_carousel_animates_onto_the_neighbour() {
        assert_eq!(
            step_action(1, true, PAGES_PER_REBUILD, MIDDLE_PAGE),
            StepAction::Animate(2)
        );
        assert_eq!(
            step_action(-1, true, PAGES_PER_REBUILD, MIDDLE_PAGE),
            StepAction::Animate(0)
        );
    }

    #[test]
    fn a_press_while_a_step_is_still_animating_is_queued_not_lost() {
        // Settled, but the position is on its way to the next page: the
        // carousel is already heading there, so a second scroll_to would be
        // swallowed. Hold the press for after it lands.
        assert_eq!(
            step_action(1, true, PAGES_PER_REBUILD, 1.4),
            StepAction::Queue
        );
    }

    #[test]
    fn a_press_while_a_rebuild_is_landing_is_queued_not_rebuilt_again() {
        // The frames after a swipe or a sync's rebuild, before the settle loop
        // has confirmed the middle page. A rebuild here tore down the page the
        // user was looking at.
        assert_eq!(
            step_action(1, false, PAGES_PER_REBUILD, MIDDLE_PAGE),
            StepAction::Queue
        );
    }

    #[test]
    fn a_press_of_more_than_one_period_rebuilds() {
        assert_eq!(
            step_action(3, true, PAGES_PER_REBUILD, MIDDLE_PAGE),
            StepAction::Rebuild
        );
    }

    #[test]
    fn a_press_on_a_carousel_without_its_three_pages_rebuilds() {
        assert_eq!(step_action(1, true, 1, 0.0), StepAction::Rebuild);
    }

    #[test]
    fn no_queued_presses_means_nothing_to_apply() {
        assert_eq!(pending_steps_plan(0), PendingSteps::None);
    }

    #[test]
    fn one_queued_press_animates_like_the_press_it_was() {
        assert_eq!(pending_steps_plan(1), PendingSteps::Animate(1));
        assert_eq!(pending_steps_plan(-1), PendingSteps::Animate(-1));
    }

    #[test]
    fn a_run_of_queued_presses_jumps_in_one_rebuild() {
        assert_eq!(pending_steps_plan(3), PendingSteps::Jump(3));
        assert_eq!(pending_steps_plan(-2), PendingSteps::Jump(-2));
    }

    #[test]
    fn only_the_page_being_looked_at_drives_its_siblings() {
        assert!(page_drives_siblings(1, MIDDLE_PAGE));
        assert!(!page_drives_siblings(0, MIDDLE_PAGE));
        assert!(!page_drives_siblings(2, MIDDLE_PAGE));
    }

    #[test]
    fn mid_swipe_the_nearer_page_drives() {
        assert!(page_drives_siblings(1, 1.3));
        assert!(!page_drives_siblings(2, 1.3));
        assert!(page_drives_siblings(2, 1.8));
        assert!(!page_drives_siblings(1, 1.8));
    }

    #[test]
    fn a_found_event_opens_an_hour_above_its_start() {
        let event = test_event(local_at(2026, 10, 5, 14), local_at(2026, 10, 5, 15), false);
        assert!(matches!(
            scroll_showing(&event),
            week_view::InitialScroll::AtHour(hour) if (hour - 13.0).abs() < 1e-9
        ));
    }

    #[test]
    fn a_found_event_in_the_first_hour_opens_at_midnight() {
        let event = test_event(local_at(2026, 10, 5, 0), local_at(2026, 10, 5, 1), false);
        assert!(matches!(
            scroll_showing(&event),
            week_view::InitialScroll::AtHour(hour) if hour == 0.0
        ));
    }

    #[test]
    fn a_found_all_day_event_opens_where_the_page_normally_would() {
        let event = test_event(
            local_midnight(2026, 10, 5),
            local_midnight(2026, 10, 6),
            true,
        );
        assert!(matches!(
            scroll_showing(&event),
            week_view::InitialScroll::NowOrMorning
        ));
    }
}
