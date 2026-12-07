//! The hand pointer over anything that can be clicked.
//!
//! GTK4 has no `cursor` in CSS, so it would otherwise be one call at every
//! place a button is built — about ninety in Calix, and none of them reach the
//! buttons libadwaita builds itself inside dialogs, toasts and header bars.
//! Instead, one emission hook sees every widget as it is realized, and again
//! whenever its state flags change, and decides from the widget's accessible
//! role whether it is something you click.

use gtk::AccessibleRole;
use gtk::glib::{self, gobject_ffi, translate::IntoGlib};
use gtk::prelude::*;

const POINTER: &str = "pointer";

#[derive(Debug, PartialEq, Eq)]
enum Change {
    Leave,
    Pointer,
    Clear,
}

/// What a widget's cursor should become. A cursor some other code set, such
/// as an event block's `grab`, is left alone; only the pointer this module
/// gave is ever taken back, when the widget can no longer be clicked.
fn change(
    role: AccessibleRole,
    activatable_row: bool,
    sensitive: bool,
    current: Option<&str>,
) -> Change {
    if current.is_some_and(|name| name != POINTER) {
        return Change::Leave;
    }
    let clickable = activatable_row
        || matches!(
            role,
            AccessibleRole::Button
                | AccessibleRole::ToggleButton
                | AccessibleRole::Checkbox
                | AccessibleRole::Radio
                | AccessibleRole::Switch
                | AccessibleRole::Link
                | AccessibleRole::Tab
                | AccessibleRole::MenuItem
                | AccessibleRole::MenuItemCheckbox
                | AccessibleRole::MenuItemRadio
        );
    match (clickable && sensitive, current) {
        (true, None) => Change::Pointer,
        (false, Some(_)) => Change::Clear,
        _ => Change::Leave,
    }
}

/// Hooks `realize` and `state-flags-changed` for every widget in the process.
/// Call once, after GTK is initialized.
pub fn install() {
    // Holding the class keeps `GtkWidget`'s signals registered for the lookup,
    // even if no widget has been built yet.
    let Some(_class) = glib::Class::<gtk::Widget>::from_type(gtk::Widget::static_type()) else {
        return;
    };
    for name in ["realize", "state-flags-changed"] {
        let Some(signal) = glib::subclass::SignalId::lookup(name, gtk::Widget::static_type())
        else {
            continue;
        };
        // SAFETY: `on_widget_signal` matches `GSignalEmissionHook`, needs no
        // user data, and stays valid for the life of the process, as the hook
        // does.
        unsafe {
            gobject_ffi::g_signal_add_emission_hook(
                signal.into_glib(),
                0,
                Some(on_widget_signal),
                std::ptr::null_mut(),
                None,
            );
        }
    }
}

unsafe extern "C" fn on_widget_signal(
    _hint: *mut gobject_ffi::GSignalInvocationHint,
    n_params: std::ffi::c_uint,
    params: *const gobject_ffi::GValue,
    _data: glib::ffi::gpointer,
) -> glib::ffi::gboolean {
    if n_params > 0 && !params.is_null() {
        // SAFETY: GLib passes the emitting instance as the first of `n_params`
        // initialized values, and `glib::Value` is a transparent `GValue`.
        let instance = unsafe { &*params.cast::<glib::Value>() };
        if let Ok(widget) = instance.get::<gtk::Widget>() {
            apply(&widget);
        }
    }
    // Keep the hook installed.
    glib::ffi::GTRUE
}

fn apply(widget: &gtk::Widget) {
    let current = widget.cursor().and_then(|cursor| cursor.name());
    let activatable_row = widget
        .downcast_ref::<gtk::ListBoxRow>()
        .is_some_and(|row| row.is_activatable());
    match change(
        widget.accessible_role(),
        activatable_row,
        widget.is_sensitive(),
        current.as_deref(),
    ) {
        Change::Leave => {}
        Change::Pointer => widget.set_cursor_from_name(Some(POINTER)),
        Change::Clear => widget.set_cursor(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_button_gets_the_pointer() {
        assert_eq!(
            change(AccessibleRole::Button, false, true, None),
            Change::Pointer
        );
    }

    #[test]
    fn switches_checkboxes_toggles_and_links_get_the_pointer_too() {
        for role in [
            AccessibleRole::Switch,
            AccessibleRole::Checkbox,
            AccessibleRole::Radio,
            AccessibleRole::ToggleButton,
            AccessibleRole::Link,
            AccessibleRole::Tab,
            AccessibleRole::MenuItem,
        ] {
            assert_eq!(change(role, false, true, None), Change::Pointer, "{role:?}");
        }
    }

    #[test]
    fn text_and_containers_keep_the_arrow() {
        for role in [
            AccessibleRole::Label,
            AccessibleRole::Generic,
            AccessibleRole::TextBox,
        ] {
            assert_eq!(change(role, false, true, None), Change::Leave, "{role:?}");
        }
    }

    #[test]
    fn an_activatable_list_row_gets_the_pointer() {
        assert_eq!(
            change(AccessibleRole::ListItem, true, true, None),
            Change::Pointer
        );
    }

    #[test]
    fn a_disabled_button_gets_no_pointer() {
        assert_eq!(
            change(AccessibleRole::Button, false, false, None),
            Change::Leave
        );
    }

    #[test]
    fn a_button_that_is_disabled_later_gives_its_pointer_back() {
        assert_eq!(
            change(AccessibleRole::Button, false, false, Some("pointer")),
            Change::Clear
        );
    }

    #[test]
    fn a_cursor_set_elsewhere_is_never_replaced() {
        assert_eq!(
            change(AccessibleRole::Button, false, true, Some("grab")),
            Change::Leave
        );
        assert_eq!(
            change(AccessibleRole::Button, false, false, Some("grab")),
            Change::Leave
        );
    }

    #[test]
    fn a_button_that_already_has_the_pointer_is_left_as_it_is() {
        assert_eq!(
            change(AccessibleRole::Button, false, true, Some("pointer")),
            Change::Leave
        );
    }
}
