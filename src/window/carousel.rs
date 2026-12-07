//! The three-page carousel: settling a rebuild on its middle page, recycling
//! pages after a swipe or a step, and keeping the timed pages scrolled together.

use super::*;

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
pub(super) struct CarouselSync {
    /// Bumped by every rebuild. The current value names the only rebuild
    /// whose settle loop is still allowed to speak for the carousel.
    generation: u64,
    /// The generation whose recentering was actually confirmed on screen.
    settled: Option<u64>,
}

impl CarouselSync {
    /// Claims the carousel for a new rebuild, invalidating any in-flight one,
    /// and returns the generation that rebuild should identify itself by.
    pub(super) fn begin_rebuild(&mut self) -> u64 {
        self.generation += 1;
        self.settled = None;
        self.generation
    }

    /// Records that `generation` verified itself parked on the middle page. A
    /// superseded generation is ignored, so a late loop can never vouch for a
    /// newer rebuild it knows nothing about.
    pub(super) fn mark_settled(&mut self, generation: u64) {
        if self.owns(generation) {
            self.settled = Some(generation);
        }
    }

    /// Whether a settle loop running as `generation` is still authoritative.
    pub(super) fn owns(&self, generation: u64) -> bool {
        generation == self.generation
    }

    /// Whether the carousel is verifiably parked where the model says it is.
    /// This is the only state in which `page-changed` means "the user
    /// swiped" — at any other moment it's fallout from our own scrolling,
    /// or from a rebuild that hasn't landed yet.
    pub(super) fn is_settled(&self) -> bool {
        self.settled == Some(self.generation)
    }
}

/// Everything one frame of the recentering loop can observe.
#[derive(Debug, Clone, Copy)]
pub(super) struct SettleFrame {
    /// This loop's generation is still the current one.
    pub(super) owns_carousel: bool,
    /// The page this loop is centering on is still in the carousel.
    pub(super) page_attached: bool,
    /// Carousel width. Zero means no allocation yet, or a frame clock stalled
    /// while the screen is blanked/locked, and `scroll_to` would silently
    /// no-op because it resolves its jump as `position * width`.
    pub(super) width: i32,
    /// `AdwCarousel:position`, in pages.
    pub(super) position: f64,
    /// This loop has already issued a `scroll_to` of its own, with real
    /// geometry, for its own rebuild.
    pub(super) scrolled: bool,
}

/// What one frame-clock step of recentering a rebuilt carousel should do.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum SettleAction {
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

pub(super) fn settle_action(frame: SettleFrame) -> SettleAction {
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
pub(super) struct RecyclePlan {
    /// Remove the carousel's first child rather than its last.
    pub(super) drop_first: bool,
    /// Insert the replacement at the front rather than appending it.
    pub(super) insert_first: bool,
    /// Move the far page here. `-1` is the end of the carousel.
    pub(super) reorder_to: i32,
}

pub(super) fn recycle_plan(delta: i32) -> RecyclePlan {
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
pub(super) fn park_after_reorder(carousel: &adw::Carousel, page: &gtk::Widget) {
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
pub(super) fn swipe_delta(index: u32) -> Option<i32> {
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
pub(super) enum StepAction {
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
pub(super) fn step_action(delta: i32, settled: bool, n_pages: u32, position: f64) -> StepAction {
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
pub(super) enum PendingSteps {
    None,
    Animate(i32),
    Jump(i32),
}

pub(super) fn pending_steps_plan(pending: i32) -> PendingSteps {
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
pub(super) enum QuietRedraw {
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
pub(super) struct ShownPeriod {
    pub(super) mode: ViewMode,
    pub(super) date: NaiveDate,
}

/// A redraw that does not change the week or the day can keep the pages it
/// already has. Rebuilding them destroys the one on screen, and that is the
/// flash that shows up on its own when a sync lands.
pub(super) fn quiet_redraw(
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
pub(super) fn scroll_showing(event: &Event) -> week_view::InitialScroll {
    if event.all_day {
        return week_view::InitialScroll::NowOrMorning;
    }
    let hour = f64::from(event.start.hour()) + f64::from(event.start.minute()) / 60.0;
    week_view::InitialScroll::AtHour((hour - 1.0).max(0.0))
}

/// Keeps the three timed pages at one scroll offset: whichever page is being
/// looked at drives the other two, so a swipe or a step reveals the neighbour
/// at the same hours rather than at wherever it happened to open.
///
/// Connected once, when the page is built. The handler walks up to the
/// carousel from the page rather than capturing it, and holds the page weakly:
/// the page owns the scroll container that owns the adjustment this sits on.
pub(super) fn link_page_scroll(page: &gtk::Widget) {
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
pub(super) fn install_hour_grid_swipe_guard(carousel: &adw::Carousel) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::test_support::*;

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
