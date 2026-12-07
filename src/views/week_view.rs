use crate::date_util::week_dates;
use crate::locale;
use crate::store::Event;
use crate::views::{
    EditFn, EventSelection, MoveFn, PageActions, Slot, SlotGrain, add_slot_menu,
    drag::{BlockPlacement, TimedGrid, drop_start_day, parse_drag_payload},
    event_occurs_on_day, event_widget, smooth_scroll,
};
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveTime, Timelike};
use gtk::prelude::*;
use std::cell::Cell;
use std::rc::Rc;

/// Bounds for the height (px) of one hour row in the timed grid. The minimum
/// fits the whole 24-hour day on screen at once; the maximum stretches it out
/// for fine detail. Zoom — the header buttons and trackpad pinch — moves
/// freely between them, so the height is continuous, not a fixed set of stops.
pub const MIN_HOUR_ROW_HEIGHT: i32 = 20;
pub const MAX_HOUR_ROW_HEIGHT: i32 = 160;
/// The height used before the user has ever adjusted the zoom.
pub const DEFAULT_HOUR_ROW_HEIGHT: i32 = 48;
const GUTTER_WIDTH: i32 = 56;
const MIN_EVENT_BLOCK_HEIGHT: i32 = 20;

/// Where a freshly rendered timed grid should scroll to.
#[derive(Clone, Copy)]
pub enum InitialScroll {
    /// A couple hours before now if today is in range, otherwise 8 AM — the
    /// sensible landing spot when navigating to a period.
    NowOrMorning,
    /// Put this (fractional) hour at the top of the viewport. Used when a page
    /// is re-rendered in place — e.g. its grid rebuilt at a new zoom — so the
    /// time the user was looking at stays put instead of jumping to "now".
    AtHour(f64),
}

/// Builds a full week page: day-of-week header plus a scrollable 24-hour
/// grid, with a "now" indicator line on today's column if it's in view.
/// `events` should already be scoped to (at least) the visible week.
/// Clicking an empty hour slot selects it — that is where Ctrl+V pastes — and
/// double-clicking calls `on_create` with that moment; clicking an event block
/// calls `on_edit` with that event.
pub fn build(
    anchor: NaiveDate,
    events: &[Event],
    actions: PageActions,
    hour_row_height: i32,
    initial_scroll: InitialScroll,
) -> gtk::Widget {
    build_days(
        week_dates(anchor).to_vec(),
        events,
        actions,
        hour_row_height,
        initial_scroll,
    )
}

pub fn build_day(
    day: NaiveDate,
    events: &[Event],
    actions: PageActions,
    hour_row_height: i32,
    initial_scroll: InitialScroll,
) -> gtk::Widget {
    build_days(vec![day], events, actions, hour_row_height, initial_scroll)
}

fn build_days(
    days: Vec<NaiveDate>,
    events: &[Event],
    actions: PageActions,
    hour_row_height: i32,
    initial_scroll: InitialScroll,
) -> gtk::Widget {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.set_hexpand(true);
    root.set_vexpand(true);
    // Opaque, so a neighbour stacked on this page for a frame cannot show
    // through the grid. The window behind the carousel is the same colour.
    root.add_css_class("week-page");
    let today = Local::now().date_naive();
    let gutter_size_group = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);

    root.append(&day_header_row(&days, today, &gutter_size_group));
    root.append(&all_day_row(
        &days,
        events,
        actions.on_edit.clone(),
        actions.on_move.clone(),
        actions.events.clone(),
        &gutter_size_group,
    ));

    let grid = build_hour_grid(&days, events, actions, hour_row_height);
    let scrolled = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .overlay_scrolling(true)
        .hexpand(true)
        .vexpand(true)
        .child(&grid)
        .build();
    smooth_scroll::install(&scrolled);

    // Open at the requested hour by placing the adjustment before the grid is
    // ever allocated. GtkViewport reads the adjustment's current value back
    // when it configures the range during allocation and only clamps it, so a
    // value set now is where the first painted frame lands: no frame at
    // midnight and no jump after it. The range is given as the grid's full
    // height so the placement isn't clamped to zero on the way in; the
    // viewport replaces it with the measured range as soon as it has one.
    //
    // An idle callback cannot do this. GTK's redraw runs at GDK_PRIORITY_REDRAW
    // (120) and a default idle at G_PRIORITY_DEFAULT_IDLE (200), so the grid
    // painted at midnight and only then jumped to the hour asked for.
    let target = initial_scroll_hours(&days, today, initial_scroll) * hour_row_height as f64;
    let full_height = f64::from(24 * hour_row_height);
    let vadjustment = scrolled.vadjustment();
    vadjustment.configure(
        target,
        0.0,
        full_height,
        f64::from(hour_row_height),
        0.0,
        0.0,
    );

    // Then hold it there from the adjustment's own `changed` — emitted while
    // the viewport is allocated, inside the layout phase of a frame — until
    // the range covers the whole day, in case the measured range arrives in
    // stages and an early one clamps the value short.
    //
    // Captures the flag and nothing else. A handler owned by the adjustment
    // that captured the scrolled window — which owns that adjustment — would be
    // a reference cycle of exactly the kind `gui_leaks` exists to catch.
    let done = Cell::new(false);
    vadjustment.connect_changed(move |adjustment| {
        if done.get() {
            return;
        }
        match opening_scroll_action(
            adjustment.upper(),
            adjustment.page_size(),
            target,
            full_height,
        ) {
            OpeningScroll::Wait => {}
            OpeningScroll::PlaceAndWatch => adjustment.set_value(target),
            OpeningScroll::PlaceAndFinish => {
                adjustment.set_value(target);
                done.set(true);
            }
        }
    });

    root.append(&scrolled);
    root.upcast()
}

/// Swaps the day header, the all-day row, and the hour grid of a timed page
/// that is already on screen, and leaves its scroll container where it is.
///
/// The container is what holds the scroll offset and the controllers a
/// sideways swipe has to be able to find. Replacing the whole page destroys
/// it, and the carousel flash that follows is the flicker a sync used to
/// leave on the week the user was looking at.
pub(crate) fn replace_timed_contents(
    page: &gtk::Widget,
    days: &[NaiveDate],
    events: &[Event],
    actions: PageActions,
    hour_row_height: i32,
) -> bool {
    let Some(root) = page.downcast_ref::<gtk::Box>() else {
        return false;
    };
    let Some(scrolled) = page.last_child().and_downcast::<gtk::ScrolledWindow>() else {
        return false;
    };

    let kept = scrolled.vadjustment().value();
    let today = Local::now().date_naive();
    let gutter_size_group = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
    let header = day_header_row(days, today, &gutter_size_group);
    if let Some(old) = child_with_css_class(root.upcast_ref(), "week-header-row") {
        let previous = old.prev_sibling();
        root.remove(&old);
        header.insert_after(root, previous.as_ref());
    } else {
        root.prepend(&header);
    }
    let all_day = all_day_row(
        days,
        events,
        actions.on_edit.clone(),
        actions.on_move.clone(),
        actions.events.clone(),
        &gutter_size_group,
    );
    if let Some(old) = child_with_css_class(root.upcast_ref(), "all-day-row") {
        let previous = old.prev_sibling();
        root.remove(&old);
        all_day.insert_after(root, previous.as_ref());
    }

    let grid = build_hour_grid(days, events, actions, hour_row_height);
    scrolled.set_child(Some(&grid));
    // The new grid's range is not measured yet. Give it the height it will
    // have, or the value we just read clamps to zero and the first painted
    // frame is midnight.
    let upper = f64::from(24 * hour_row_height);
    let adjustment = scrolled.vadjustment();
    adjustment.set_upper(upper.max(adjustment.page_size()));
    adjustment.set_value(kept.clamp(0.0, (upper - adjustment.page_size()).max(0.0)));
    true
}

fn child_with_css_class(root: &gtk::Widget, class: &str) -> Option<gtk::Widget> {
    let mut child = root.first_child();
    while let Some(widget) = child {
        if widget.has_css_class(class) {
            return Some(widget);
        }
        child = widget.next_sibling();
    }
    None
}

/// What a `changed` on the timed grid's adjustment should do about the scroll
/// position the page is meant to open at.
///
/// The range arrives in stages. Before the grid is measured, `upper` and
/// `page_size` are zero and `set_value` clamps any target to zero. Then the
/// viewport is sized but the grid is still growing, so `upper` is real but too
/// small — a target set now clamps *short*, which looks like the page opening
/// at the wrong hour. Only once `upper - page_size` covers the target does a
/// placement actually hold.
///
/// Placing on the way up rather than waiting for the final range matters,
/// because a single snapshot cannot tell a grid that is still growing from one
/// that is genuinely shorter than its viewport. What does tell them apart is
/// `full_height`, the height the grid will have once measured: a range that
/// already covers it is final. So a target that can never reach the top of
/// the viewport — an evening hour, or any hour on a day zoomed out to fit the
/// screen — is placed as far as it goes and then left alone. Left watching,
/// the handler fired on every later `changed` — each window resize, each
/// zoom — and dragged the page back to the bottom of the day after the user
/// had scrolled away from it.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum OpeningScroll {
    /// No usable range yet; anything set now clamps to zero.
    Wait,
    /// Place it, but keep watching — this may still clamp short.
    PlaceAndWatch,
    /// Place it and stop watching; the target is reachable, so it will hold.
    PlaceAndFinish,
}

fn opening_scroll_action(
    upper: f64,
    page_size: f64,
    target: f64,
    full_height: f64,
) -> OpeningScroll {
    if upper <= 0.0 || page_size <= 0.0 {
        OpeningScroll::Wait
    } else if upper - page_size >= target || upper >= full_height {
        OpeningScroll::PlaceAndFinish
    } else {
        OpeningScroll::PlaceAndWatch
    }
}

/// The (fractional) hour to place at the top of the viewport for `initial`.
fn initial_scroll_hours(days: &[NaiveDate], today: NaiveDate, initial: InitialScroll) -> f64 {
    match initial {
        InitialScroll::AtHour(hour) => hour,
        InitialScroll::NowOrMorning if days.contains(&today) => {
            Local::now().time().hour().saturating_sub(2) as f64
        }
        InitialScroll::NowOrMorning => 8.0,
    }
}

/// Builds just the scrollable hour grid (gutter + day columns + drag preview)
/// that goes inside a page's `ScrolledWindow`. Kept separate from the page
/// chrome so a page can be re-zoomed by swapping this out while reusing its
/// scroll container — which keeps the scroll position and avoids a rebuild
/// flash.
pub fn build_hour_grid(
    days: &[NaiveDate],
    events: &[Event],
    actions: PageActions,
    hour_row_height: i32,
) -> gtk::Widget {
    let today = Local::now().date_naive();

    let hour_grid = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    hour_grid.set_hexpand(true);
    hour_grid.append(&gutter_column(hour_row_height));

    let day_area = day_area();
    let timed_grid = TimedGrid::new(
        &day_area,
        days.to_vec(),
        hour_row_height,
        actions.on_move.clone(),
    );
    for day in days {
        let day_events: Vec<Event> = events
            .iter()
            .filter(|event| event_occurs_on_day(event, *day))
            .cloned()
            .collect();
        let col_index = day_column_index(days, *day);
        let column = day_column(
            *day,
            today,
            &day_events,
            actions.clone(),
            &timed_grid,
            col_index as usize,
            hour_row_height,
        );
        day_area.attach(&column, col_index, 0, 1, 1);
    }

    // Overlay a preview layer above the day columns so an in-flight drag can
    // paint where the event will land without disturbing the real blocks.
    let grid_overlay = gtk::Overlay::new();
    grid_overlay.set_hexpand(true);
    grid_overlay.set_child(Some(&day_area));
    grid_overlay.add_overlay(timed_grid.preview_layer());
    hour_grid.append(&grid_overlay);

    // Gestures hold this controller weakly. The enclosing grid owns its
    // lifetime; the controller only owns descendants, never this container.
    // Capturing it on a day column or event would create a reference cycle.
    hour_grid.connect_destroy(move |_| {
        let _keep_alive = &timed_grid;
    });

    hour_grid.upcast()
}

fn day_header_row(
    days: &[NaiveDate],
    today: NaiveDate,
    gutter_size_group: &gtk::SizeGroup,
) -> gtk::Widget {
    let row = row_with_days(gutter_size_group, |day_area| {
        for (i, day) in days.iter().enumerate() {
            let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
            col.set_hexpand(true);
            col.set_size_request(1, -1);
            col.add_css_class("week-header-cell");

            let weekday = gtk::Label::new(Some(&locale::weekday_abbreviation(day.weekday())));
            weekday.add_css_class("caption-heading");
            weekday.add_css_class("dim-label");

            let number = gtk::Label::new(Some(&day.day().to_string()));
            number.add_css_class("title-3");
            if *day == today {
                number.add_css_class("today-badge");
            }

            col.append(&weekday);
            col.append(&number);
            day_area.attach(&col, i as i32, 0, 1, 1);
        }
    });
    row.add_css_class("week-header-row");
    row
}

fn all_day_row(
    days: &[NaiveDate],
    events: &[Event],
    on_edit: EditFn,
    on_move: MoveFn,
    selected: EventSelection,
    gutter_size_group: &gtk::SizeGroup,
) -> gtk::Widget {
    let row = row_with_days(gutter_size_group, |day_area| {
        for (i, day) in days.iter().enumerate() {
            let cell = gtk::Box::new(gtk::Orientation::Vertical, 2);
            cell.set_hexpand(true);
            cell.set_size_request(1, -1);
            cell.add_css_class("all-day-cell");

            for event in events
                .iter()
                .filter(|event| event.all_day && event_occurs_on_day(event, *day))
            {
                let chip = event_widget::compact_event_button(event, *day, "event-chip", 14);
                chip.add_css_class("all-day-event");
                chip.set_halign(gtk::Align::Fill);
                chip.set_hexpand(true);
                chip.set_size_request(1, -1);
                chip.set_margin_start(2);
                chip.set_margin_end(2);

                let ev = event.clone();
                let on_edit = on_edit.clone();
                chip.connect_clicked(move |btn| on_edit(ev.clone(), btn.clone().upcast()));
                selected.restore(event.id, &chip);
                cell.append(&chip);
            }

            add_drop_target(&cell, *day, None, on_move.clone());
            day_area.attach(&cell, i as i32, 0, 1, 1);
        }
    });
    row.add_css_class("all-day-row");
    row
}

fn row_with_days(
    gutter_size_group: &gtk::SizeGroup,
    build_days: impl FnOnce(&gtk::Grid),
) -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    row.set_hexpand(true);
    row.set_homogeneous(false);

    let gutter = gtk::Box::new(gtk::Orientation::Vertical, 0);
    gutter.set_size_request(GUTTER_WIDTH, -1);
    gutter.add_css_class("week-gutter");
    gutter_size_group.add_widget(&gutter);
    row.append(&gutter);

    let day_area = day_area();
    build_days(&day_area);
    row.append(&day_area);
    row.upcast()
}

fn day_area() -> gtk::Grid {
    let grid = gtk::Grid::new();
    grid.set_hexpand(true);
    grid.set_column_homogeneous(true);
    grid
}

fn day_column_index(days: &[NaiveDate], day: NaiveDate) -> i32 {
    days.iter()
        .position(|date| *date == day)
        .expect("day belongs to the rendered range") as i32
}

/// One box stacked down the hour gutter. A label sits centred in its box, so
/// the box's vertical centre is where that hour's grid line falls — except
/// midnight, which has no line above the grid and hugs the top of the column
/// instead. The trailing entry carries no label and just pads the gutter out
/// to the full height of the day grid.
struct GutterSlot {
    hour: Option<u32>,
    height: i32,
    align_top: bool,
}

fn gutter_slots(hour_row_height: i32) -> Vec<GutterSlot> {
    // Midnight's box is only half a row tall, which shifts every box below it
    // up by half a row and so lands each label's centre on its hour line. The
    // two halves are split so they add back up to a whole row on odd heights.
    let leading = hour_row_height - hour_row_height / 2;
    let mut slots = vec![GutterSlot {
        hour: Some(0),
        height: leading,
        align_top: true,
    }];
    slots.extend((1..24).map(|hour| GutterSlot {
        hour: Some(hour),
        height: hour_row_height,
        align_top: false,
    }));
    slots.push(GutterSlot {
        hour: None,
        height: hour_row_height / 2,
        align_top: false,
    });
    slots
}

fn gutter_column(hour_row_height: i32) -> gtk::Widget {
    let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    col.set_size_request(GUTTER_WIDTH, -1);
    col.add_css_class("week-gutter");
    for slot in gutter_slots(hour_row_height) {
        let Some(hour) = slot.hour else {
            let filler = gtk::Box::new(gtk::Orientation::Vertical, 0);
            filler.set_size_request(-1, slot.height);
            col.append(&filler);
            continue;
        };
        let label = gtk::Label::new(Some(&hour_label(hour)));
        label.set_size_request(-1, slot.height);
        // The label fills its box, so it's `yalign` — not `valign` — that
        // decides where the text lands inside it.
        label.set_yalign(if slot.align_top { 0.0 } else { 0.5 });
        label.set_halign(gtk::Align::End);
        label.set_margin_end(6);
        label.add_css_class("caption");
        label.add_css_class("dim-label");
        col.append(&label);
    }
    col.upcast()
}

fn day_column(
    day: NaiveDate,
    today: NaiveDate,
    day_events: &[Event],
    actions: PageActions,
    timed_grid: &Rc<TimedGrid>,
    col_index: usize,
    hour_row_height: i32,
) -> gtk::Widget {
    let PageActions {
        on_create,
        on_edit,
        on_move,
        paste,
        slots,
        events: event_selection,
    } = actions;
    let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    col.set_hexpand(true);
    col.set_size_request(1, -1);
    if day == today {
        col.add_css_class("today-column");
    }

    let mut cells = Vec::with_capacity(24);
    for hour in 0..24u32 {
        let cell = gtk::Box::new(gtk::Orientation::Vertical, 0);
        cells.push(cell.downgrade());
        cell.set_size_request(-1, hour_row_height);
        cell.add_css_class("hour-cell");

        // The selectable unit here is the hour that is drawn, not the quarter
        // the pointer happens to be in: the highlight has to mean exactly
        // where a paste will land.
        let slot = Slot {
            day,
            time: NaiveTime::from_hms_opt(hour, 0, 0),
        };
        let click = gtk::GestureClick::new();
        let on_create = on_create.clone();
        let slots_for_click = slots.clone();
        click.connect_released(move |gesture, presses, _, _| {
            // From the gesture, not captured — see month_view's cell click.
            let Some(cell) = gesture.widget() else {
                return;
            };
            slots_for_click.select(slot, &cell);
            if presses < 2 {
                return;
            }
            if let Some(start) = hour_start(day, hour) {
                on_create(start, None);
            }
        });
        cell.add_controller(click);
        slots.restore(slot, &cell);

        col.append(&cell);
    }
    let cells: Rc<[gtk::glib::WeakRef<gtk::Box>]> = cells.into();

    let overlay = gtk::Overlay::new();
    overlay.add_css_class("week-day-column");
    overlay.set_child(Some(&col));
    add_drop_target(&overlay, day, Some(hour_row_height), on_move);

    // Dragging across empty grid space creates an event spanning exactly what
    // was drawn, rather than the default hour a click gives.
    {
        let on_create = on_create.clone();
        crate::views::drag::install_create_drag(
            &overlay,
            hour_row_height as f64,
            std::rc::Rc::new(move |start: NaiveTime, end: NaiveTime| {
                let (Some(start), Some(end)) = (
                    day.and_time(start).and_local_timezone(Local).single(),
                    day.and_time(end).and_local_timezone(Local).single(),
                ) else {
                    return;
                };
                on_create(start, Some(end));
            }),
        );
    }

    // Right-clicking empty grid space offers a new event at that spot,
    // snapped down to the quarter hour it lands in — and a paste onto this
    // day, which keeps the copied event's own time rather than the spot.
    add_slot_menu(
        &overlay,
        SlotGrain::Hour,
        move |_, y| {
            let quarter = ((y / hour_row_height as f64) * 4.0)
                .floor()
                .clamp(0.0, 95.0) as u32;
            day.and_time(NaiveTime::from_hms_opt(quarter / 4, (quarter % 4) * 15, 0)?)
                .and_local_timezone(Local)
                .single()
        },
        on_create.clone(),
        paste,
    );

    // Render each overlap cluster as its own band: a homogeneous grid whose
    // column count is the cluster's lane count, positioned over the cluster's
    // time range. Events in a cluster split its width equally; a lone event's
    // cluster is one column, so it spans the whole day column. Bands cover only
    // their own time range, so gaps between events stay clickable.
    let layouts = timed_event_layouts(day, day_events);
    let mut index = 0;
    while index < layouts.len() {
        let cluster = layouts[index].cluster;
        let columns = layouts[index].columns.max(1);
        let mut end = index;
        while end < layouts.len() && layouts[end].cluster == cluster {
            end += 1;
        }
        let cluster_layouts = &layouts[index..end];

        let band_start_hour = cluster_layouts
            .iter()
            .map(|layout| layout.start_hour)
            .fold(f64::INFINITY, f64::min);
        let band_top = (band_start_hour * hour_row_height as f64).round() as i32;
        let band_height = cluster_layouts
            .iter()
            .map(|layout| {
                let top = (layout.start_hour * hour_row_height as f64).round() as i32;
                let height = (((layout.end_hour - layout.start_hour) * hour_row_height as f64)
                    .round() as i32)
                    .max(MIN_EVENT_BLOCK_HEIGHT);
                (top - band_top) + height
            })
            .max()
            .unwrap_or(MIN_EVENT_BLOCK_HEIGHT);

        let event_layer = gtk::Grid::new();
        event_layer.set_hexpand(true);
        event_layer.set_column_homogeneous(true);
        event_layer.set_halign(gtk::Align::Fill);
        event_layer.set_valign(gtk::Align::Start);
        event_layer.set_margin_top(band_top);
        event_layer.set_size_request(-1, band_height);

        let lane_layers = (0..columns)
            .map(|lane| {
                let lane_background = gtk::Box::new(gtk::Orientation::Vertical, 0);
                lane_background.set_size_request(-1, band_height);
                // The band covers the hour cells for its whole span, so the
                // empty part of a lane stands in for them: it selects the
                // hour drawn under it and creates an event on a double-click.
                let click = gtk::GestureClick::new();
                let cells = cells.clone();
                let slots = slots.clone();
                let on_create = on_create.clone();
                click.connect_released(move |_, presses, _, y| {
                    let hour = band_hour(band_top, y, hour_row_height);
                    let Some(cell) = cells.get(hour as usize).and_then(|cell| cell.upgrade())
                    else {
                        return;
                    };
                    slots.select(
                        Slot {
                            day,
                            time: NaiveTime::from_hms_opt(hour, 0, 0),
                        },
                        &cell,
                    );
                    if presses < 2 {
                        return;
                    }
                    if let Some(start) = hour_start(day, hour) {
                        on_create(start, None);
                    }
                });
                lane_background.add_controller(click);
                let lane_layer = gtk::Overlay::new();
                lane_layer.set_child(Some(&lane_background));
                lane_layer.set_hexpand(true);
                event_layer.attach(&lane_layer, lane as i32, 0, 1, 1);
                lane_layer
            })
            .collect::<Vec<_>>();

        for layout in cluster_layouts {
            let event = layout.event;
            let top = (layout.start_hour * hour_row_height as f64).round() as i32;
            let height = (((layout.end_hour - layout.start_hour) * hour_row_height as f64).round()
                as i32)
                .max(MIN_EVENT_BLOCK_HEIGHT);

            // An event spanning midnight is clipped to this day's block; an
            // edge is only draggable when it's the event's own start/end.
            // Ending exactly at next midnight still counts as ending here —
            // that's the block's 24:00 bottom edge.
            let starts_here = event.start.date_naive() == day;
            let ends_here = event.end.date_naive() == day
                || (event.end.time() == NaiveTime::MIN
                    && day.succ_opt() == Some(event.end.date_naive()));

            let block = event_widget::timed_event_widget(
                event,
                "event-block",
                MIN_EVENT_BLOCK_HEIGHT,
                on_edit.clone(),
                timed_grid,
                &BlockPlacement {
                    col: col_index,
                    top_px: top as f64,
                    height_px: height as f64,
                    starts_here,
                    ends_here,
                },
                &event_selection,
            );
            block.set_valign(gtk::Align::Start);
            block.set_halign(gtk::Align::Fill);
            block.set_hexpand(true);
            // Positioned relative to the band; `top_px` above stays absolute so
            // the drag math is unaffected.
            block.set_margin_top(top - band_top);
            block.set_size_request(-1, height);
            block.set_margin_start(2);
            block.set_margin_end(2);
            lane_layers[layout.lane].add_overlay(&block);
        }

        overlay.add_overlay(&event_layer);
        index = end;
    }

    if day == today {
        add_now_indicator(&overlay, hour_row_height);
    }

    overlay.upcast()
}

/// The hour row under a point `y` pixels into a cluster band that starts
/// `band_top` pixels down the day.
fn band_hour(band_top: i32, y: f64, hour_row_height: i32) -> u32 {
    ((band_top as f64 + y) / hour_row_height as f64)
        .floor()
        .clamp(0.0, 23.0) as u32
}

/// Where a click on `hour` puts a new event.
fn hour_start(day: NaiveDate, hour: u32) -> Option<DateTime<Local>> {
    day.and_time(NaiveTime::from_hms_opt(hour, 0, 0)?)
        .and_local_timezone(Local)
        .single()
}

fn add_drop_target(
    widget: &impl IsA<gtk::Widget>,
    date: NaiveDate,
    hour_height: Option<i32>,
    on_move: MoveFn,
) {
    let drop = gtk::DropTarget::new(String::static_type(), gtk::gdk::DragAction::MOVE);
    drop.connect_drop(move |_, value, _, y| {
        let Ok(event_id) = value.get::<String>() else {
            return false;
        };
        let Some((kind, event_id, source_day, grab_offset)) = parse_drag_payload(&event_id) else {
            return false;
        };
        let time = hour_height.and_then(|hour_height| time_for_y(y, hour_height));
        let start_day = drop_start_day(date, grab_offset, time.is_some());
        on_move(kind, event_id, start_day, time, source_day);
        true
    });
    widget.add_controller(drop);
}

fn time_for_y(y: f64, hour_height: i32) -> Option<NaiveTime> {
    let slots = ((y / hour_height as f64) * 2.0).floor().clamp(0.0, 47.0) as u32;
    NaiveTime::from_hms_opt(slots / 2, (slots % 2) * 30, 0)
}

/// Widget name carried by the "now" indicator box so a periodic clock tick can
/// find it in the live widget tree and slide it to the current time in place.
pub const NOW_INDICATOR_WIDGET_NAME: &str = "calix-now-indicator";

/// Top margin (px) that puts the "now" indicator at the current time of day on
/// a grid with the given hour-row height.
pub fn now_indicator_margin_top(hour_row_height: i32) -> i32 {
    let now = Local::now().time();
    let offset = (now.hour() as f64 + now.minute() as f64 / 60.0) * hour_row_height as f64;
    offset.round() as i32
}

fn add_now_indicator(overlay: &gtk::Overlay, hour_row_height: i32) {
    let indicator = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    indicator.set_widget_name(NOW_INDICATOR_WIDGET_NAME);
    indicator.set_can_target(false);
    indicator.set_valign(gtk::Align::Start);
    indicator.set_halign(gtk::Align::Fill);
    indicator.set_margin_top(now_indicator_margin_top(hour_row_height));
    indicator.set_size_request(-1, 8);

    let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dot.add_css_class("now-dot");
    dot.set_valign(gtk::Align::Center);
    dot.set_size_request(8, 8);

    let line = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    line.add_css_class("now-line");
    line.set_valign(gtk::Align::Center);
    line.set_hexpand(true);
    line.set_size_request(-1, 2);

    indicator.append(&dot);
    indicator.append(&line);
    overlay.add_overlay(&indicator);
}

fn hour_label(hour: u32) -> String {
    crate::date_util::hour_label(hour, locale::clock())
}

struct TimedEventLayout<'a> {
    event: &'a Event,
    start_hour: f64,
    end_hour: f64,
    /// Column index within this event's overlap cluster.
    lane: usize,
    /// Number of columns in this event's overlap cluster. The event is rendered
    /// `1 / columns` of the day-column width, so a non-overlapping event
    /// (`columns == 1`) fills the whole width and overlapping events take an
    /// equal fractional share (half or less).
    columns: usize,
    /// Index of the overlap cluster, so the renderer can group a cluster's
    /// events into a single width-splitting grid.
    cluster: usize,
}

fn timed_event_layouts(day: NaiveDate, events: &[Event]) -> Vec<TimedEventLayout<'_>> {
    let mut layouts: Vec<TimedEventLayout<'_>> = events
        .iter()
        .filter(|event| !event.all_day)
        .filter_map(|event| {
            let start_hour = if event.start.date_naive() < day {
                0.0
            } else {
                hour_fraction(event.start)
            };
            let end_hour = if event.end.date_naive() > day {
                24.0
            } else {
                hour_fraction(event.end)
            };
            // An event that ends the moment it starts has no height, but it
            // is still an event on the day it starts — unlike one that merely
            // ended at this day's midnight, which has nothing left to show.
            let instant_today = end_hour == start_hour && event.start.date_naive() == day;
            (end_hour > start_hour || instant_today).then_some(TimedEventLayout {
                event,
                start_hour,
                end_hour,
                lane: 0,
                columns: 1,
                cluster: 0,
            })
        })
        .collect();
    layouts.sort_by(|left, right| {
        left.start_hour
            .total_cmp(&right.start_hour)
            .then_with(|| left.end_hour.total_cmp(&right.end_hour))
    });

    // Split into overlap clusters — maximal runs of transitively overlapping
    // events — and pack each cluster into as few columns as it needs. Width is
    // shared only within a cluster, so a run with no overlap is a one-column
    // cluster that spans the full day-column width.
    let mut cluster = 0;
    let mut index = 0;
    while index < layouts.len() {
        let mut cluster_end = layouts[index].end_hour;
        let mut end = index + 1;
        while end < layouts.len() && layouts[end].start_hour < cluster_end {
            cluster_end = cluster_end.max(layouts[end].end_hour);
            end += 1;
        }

        let mut lane_ends: Vec<f64> = Vec::new();
        for layout in &mut layouts[index..end] {
            let lane = lane_ends
                .iter()
                .position(|lane_end: &f64| *lane_end <= layout.start_hour)
                .unwrap_or_else(|| {
                    lane_ends.push(0.0);
                    lane_ends.len() - 1
                });
            lane_ends[lane] = layout.end_hour;
            layout.lane = lane;
            layout.cluster = cluster;
        }
        let columns = lane_ends.len();
        for layout in &mut layouts[index..end] {
            layout.columns = columns;
        }

        cluster += 1;
        index = end;
    }
    layouts
}

fn hour_fraction(datetime: DateTime<Local>) -> f64 {
    datetime.hour() as f64 + datetime.minute() as f64 / 60.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn a_click_in_a_cluster_band_names_the_hour_drawn_under_it() {
        // A band starting at 09:00 on a 60px grid: 70px down is 10:10.
        assert_eq!(band_hour(540, 70.0, 60), 10);
        assert_eq!(band_hour(540, 0.0, 60), 9);
        // The band can run past the last hour row; the click still lands on it.
        assert_eq!(band_hour(1380, 90.0, 60), 23);
    }

    /// The y offset of the point each gutter label is drawn at, per hour.
    fn label_offsets(hour_row_height: i32) -> Vec<(u32, i32)> {
        let mut y = 0;
        let mut offsets = Vec::new();
        for slot in gutter_slots(hour_row_height) {
            if let Some(hour) = slot.hour {
                let drawn_at = if slot.align_top {
                    y
                } else {
                    y + slot.height / 2
                };
                offsets.push((hour, drawn_at));
            }
            y += slot.height;
        }
        offsets
    }

    #[test]
    fn hour_labels_follow_the_process_clock() {
        // No setlocale in this binary, so the C locale's 24-hour clock.
        assert_eq!(hour_label(0), "0:00");
        assert_eq!(hour_label(9), "9:00");
        assert_eq!(hour_label(13), "13:00");
    }

    #[test]
    fn every_gutter_label_sits_on_its_own_hour_line() {
        for hour_row_height in [37, 48, 60] {
            for (hour, drawn_at) in label_offsets(hour_row_height) {
                assert_eq!(
                    drawn_at,
                    hour as i32 * hour_row_height,
                    "{hour}:00 at row height {hour_row_height}"
                );
            }
        }
    }

    #[test]
    fn the_hour_gutter_is_exactly_as_tall_as_the_day_grid() {
        for hour_row_height in [37, 48, 60] {
            let total: i32 = gutter_slots(hour_row_height)
                .iter()
                .map(|slot| slot.height)
                .sum();
            assert_eq!(total, 24 * hour_row_height);
        }
    }

    fn event(id: i64, start_hour: u32, end_hour: u32) -> Event {
        let start = Local
            .with_ymd_and_hms(2026, 7, 9, start_hour, 0, 0)
            .single()
            .unwrap();
        let end = Local
            .with_ymd_and_hms(2026, 7, 9, end_hour, 0, 0)
            .single()
            .unwrap();
        Event {
            id,
            calendar_id: 1,
            calendar_name: "Local".to_string(),
            calendar_color: "#3584e4".to_string(),
            account_provider: None,
            account_provider_id: None,
            account_token_key: None,
            google_calendar_id: None,
            title: format!("Event {id}"),
            start,
            end,
            all_day: false,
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

    #[test]
    fn an_event_that_ends_the_moment_it_starts_still_gets_a_block() {
        // A reminder-style event from a provider: start and end are the same
        // instant. Month view shows it; the hour grid has to as well, or it
        // can't be clicked there.
        let day = NaiveDate::from_ymd_opt(2026, 7, 9).unwrap();
        let events = vec![event(1, 9, 9)];

        let layouts = timed_event_layouts(day, &events);

        assert_eq!(layouts.len(), 1);
        assert_eq!(layouts[0].start_hour, 9.0);
    }

    #[test]
    fn an_event_that_ended_at_midnight_does_not_spill_into_the_next_day() {
        let events = [event(1, 22, 23)];
        let mut overnight = events[0].clone();
        overnight.end = overnight.start + chrono::Duration::hours(2);
        let next_day = NaiveDate::from_ymd_opt(2026, 7, 10).unwrap();

        assert!(timed_event_layouts(next_day, &[overnight]).is_empty());
    }

    #[test]
    fn overlapping_events_are_split_into_lanes() {
        let events = vec![event(1, 9, 11), event(2, 9, 10), event(3, 10, 12)];
        let day = events[0].start.date_naive();

        let layouts = timed_event_layouts(day, &events);

        assert_eq!(layouts.len(), 3);
        assert_eq!(layouts[0].event.id, 2);
        assert_eq!(layouts[1].event.id, 1);
        assert_eq!(layouts[2].event.id, 3);
        assert_ne!(layouts[0].lane, layouts[1].lane);
        assert_eq!(layouts[0].lane, layouts[2].lane);
        // All three are transitively linked (1 overlaps both 2 and 3), so they
        // form one two-column cluster and each takes half the width.
        assert!(layouts.iter().all(|layout| layout.cluster == 0));
        assert!(layouts.iter().all(|layout| layout.columns == 2));
    }

    #[test]
    fn non_overlapping_events_each_span_full_width() {
        let events = vec![event(1, 9, 10), event(2, 14, 15)];
        let day = events[0].start.date_naive();

        let layouts = timed_event_layouts(day, &events);

        assert_eq!(layouts.len(), 2);
        assert!(layouts.iter().all(|layout| layout.columns == 1));
        assert_ne!(layouts[0].cluster, layouts[1].cluster);
    }

    #[test]
    fn only_the_overlapping_cluster_is_split() {
        // A lone morning event, then an overlapping pair in the afternoon.
        let events = vec![event(1, 9, 10), event(2, 12, 13), event(3, 12, 14)];
        let day = events[0].start.date_naive();

        let layouts = timed_event_layouts(day, &events);

        let lone = layouts.iter().find(|layout| layout.event.id == 1).unwrap();
        assert_eq!(lone.columns, 1);

        let overlap: Vec<_> = layouts
            .iter()
            .filter(|layout| layout.event.id != 1)
            .collect();
        assert!(overlap.iter().all(|layout| layout.columns == 2));
        assert!(
            overlap
                .iter()
                .all(|layout| layout.cluster == overlap[0].cluster)
        );
        assert_ne!(lone.cluster, overlap[0].cluster);
    }

    #[test]
    fn an_unallocated_grid_waits_for_a_range_before_its_opening_scroll() {
        assert_eq!(
            opening_scroll_action(0.0, 0.0, 384.0, 1152.0),
            OpeningScroll::Wait
        );
    }

    #[test]
    fn a_viewport_with_no_content_measured_yet_waits() {
        assert_eq!(
            opening_scroll_action(0.0, 600.0, 384.0, 1152.0),
            OpeningScroll::Wait
        );
    }

    #[test]
    fn a_grid_tall_enough_to_reach_the_target_places_it_once_and_stops() {
        assert_eq!(
            opening_scroll_action(1152.0, 600.0, 384.0, 1152.0),
            OpeningScroll::PlaceAndFinish
        );
    }

    #[test]
    fn a_grid_still_growing_places_what_it_can_and_keeps_watching() {
        // Measured, but only far enough to scroll 100px against a 384px target.
        assert_eq!(
            opening_scroll_action(700.0, 600.0, 384.0, 1152.0),
            OpeningScroll::PlaceAndWatch
        );
    }

    #[test]
    fn a_grid_short_of_its_full_day_keeps_watching() {
        // Shorter than its viewport, so the placement clamps to zero. Until the
        // whole day has been measured this can't be told apart from a grid
        // that is still growing, which must not be declared finished.
        assert_eq!(
            opening_scroll_action(300.0, 600.0, 384.0, 1152.0),
            OpeningScroll::PlaceAndWatch
        );
    }

    #[test]
    fn an_evening_target_past_the_last_scrollable_hour_stops_once_the_day_is_measured() {
        // 9 PM at 48px an hour can never reach the top of a 600px viewport.
        // Still watching after this, the handler would drag the view back to
        // the bottom on every resize the user makes.
        assert_eq!(
            opening_scroll_action(1152.0, 600.0, 1008.0, 1152.0),
            OpeningScroll::PlaceAndFinish
        );
    }

    #[test]
    fn a_zoomed_out_day_shorter_than_its_viewport_stops_once_measured() {
        assert_eq!(
            opening_scroll_action(480.0, 600.0, 160.0, 480.0),
            OpeningScroll::PlaceAndFinish
        );
    }
}
