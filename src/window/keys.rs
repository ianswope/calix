//! Which key means what: the keyboard map, kept free of widgets so it can be
//! tested without a display.

use super::*;

/// A command reachable from the keyboard.
///
/// Kept separate from the widgets that perform it so the mapping is a pure
/// function: which key means what is the part worth testing, and it needs no
/// display to check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyCommand {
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
/// The command a key press means for the grid. A dialog or popover on screen
/// takes all of them: it sits inside the window, so a chord its focused widget
/// doesn't claim bubbles up here, and Ctrl+X on a switch would otherwise
/// delete the event behind the dialog.
pub(super) fn grid_command(
    key: gdk::Key,
    state: gdk::ModifierType,
    dialog_open: bool,
) -> Option<KeyCommand> {
    if dialog_open {
        return None;
    }
    key_command(key, state)
}

/// The selected event as the store holds it now. The selection is taken at
/// click time and outlives edits, drags and syncs, so what goes on the
/// clipboard — and into the undo record of a cut — is read fresh. `None`
/// means the row is gone.
pub(super) fn current_selection(snapshot: &Event, stored: Option<Event>) -> Option<Event> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::test_support::*;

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
}
