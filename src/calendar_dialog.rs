use crate::store::{Calendar, SidebarGroup, Store};
use adw::prelude::*;
use gtk::glib;
use gtk::glib::clone;
use std::rc::Rc;

pub fn build_list(store: Rc<Store>, on_changed: impl Fn() + 'static) -> gtk::Widget {
    let on_changed = Rc::new(on_changed);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_hexpand(true);
    content.set_vexpand(true);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);

    add_account_sections(
        &content,
        store.clone(),
        on_changed.clone(),
        "Google Calendar",
        "google",
    );
    add_account_sections(
        &content,
        store.clone(),
        on_changed.clone(),
        "Apple iCloud",
        "icloud",
    );
    add_account_sections(
        &content,
        store.clone(),
        on_changed.clone(),
        "Other calendar accounts",
        "caldav",
    );
    add_account_sections(
        &content,
        store.clone(),
        on_changed.clone(),
        "Subscribed calendars",
        "webcal",
    );

    if let Ok(local_calendars) = store.local_calendars()
        && !local_calendars.is_empty()
    {
        let group = adw::PreferencesGroup::new();
        group.add(&calendar_group(
            SidebarGroup::Local,
            "On My Computer",
            "Local calendar",
            local_calendars,
            store.clone(),
            on_changed.clone(),
        ));
        content.append(&group);
    }

    // Unscrolled: the sidebar owns the scrolled window, so its position
    // outlives every rebuild of what is in it.
    content.upcast()
}

fn add_account_sections(
    content: &gtk::Box,
    store: Rc<Store>,
    on_changed: Rc<dyn Fn()>,
    title: &str,
    provider: &str,
) {
    let accounts = match provider {
        "google" => store.google_accounts(),
        "icloud" => store.icloud_accounts(),
        "caldav" => store.caldav_accounts(),
        "webcal" => store.accounts_for_provider("webcal"),
        _ => return,
    };

    match accounts {
        Ok(accounts) if accounts.is_empty() => {}
        Ok(accounts) => {
            let account_count = accounts.len();
            let calendar_count = accounts
                .iter()
                .filter_map(|account| store.calendars_for_account(account.id).ok())
                .map(|calendars| calendars.len())
                .sum::<usize>();
            let group = adw::PreferencesGroup::builder()
                .title(title)
                .description(format!(
                    "{calendar_count} calendar{} from {account_count} account{}",
                    if calendar_count == 1 { "" } else { "s" },
                    if account_count == 1 { "" } else { "s" }
                ))
                .build();

            for account in accounts {
                let calendars = store.calendars_for_account(account.id).unwrap_or_default();
                group.add(&calendar_group(
                    SidebarGroup::Account(account.id),
                    &account.display_name,
                    match provider {
                        "google" => "Google Calendar",
                        "icloud" => "Apple iCloud calendar",
                        "webcal" => "Subscribed calendar",
                        _ => "Online calendar",
                    },
                    calendars,
                    store.clone(),
                    on_changed.clone(),
                ));
            }
            content.append(&group);
        }
        Err(_) => {
            let error_group = adw::PreferencesGroup::new();
            error_group.add(
                &adw::ActionRow::builder()
                    .title("Could not load calendars")
                    .build(),
            );
            content.append(&error_group);
        }
    }
}

/// One account's calendars, or the local ones, under a row that folds them
/// away (#40). Whether it is folded is kept in the store, so a sync rebuilding
/// the list, or a restart, leaves it as it was.
fn calendar_group(
    fold: SidebarGroup,
    title: &str,
    calendar_kind: &str,
    calendars: Vec<Calendar>,
    store: Rc<Store>,
    on_changed: Rc<dyn Fn()>,
) -> adw::ExpanderRow {
    let group = adw::ExpanderRow::builder()
        .title(gtk::glib::markup_escape_text(title))
        .subtitle(match calendars.len() {
            1 => "1 calendar".to_string(),
            count => format!("{count} calendars"),
        })
        .expanded(!store.sidebar_group_folded(fold))
        .build();
    group.set_title_lines(1);

    if calendars.is_empty() {
        group.add_row(
            &adw::ActionRow::builder()
                .title("No calendars found")
                .subtitle("Sync this account to fetch its calendars")
                .build(),
        );
    } else {
        for calendar in calendars {
            group.add_row(&calendar_row(
                calendar,
                calendar_kind,
                store.clone(),
                on_changed.clone(),
            ));
        }
    }

    group.connect_expanded_notify(move |group| {
        // A preference: failing to save it only means it opens again later.
        let _ = store.set_sidebar_group_folded(fold, !group.is_expanded());
    });
    group
}

fn calendar_row(
    calendar: Calendar,
    calendar_kind: &str,
    store: Rc<Store>,
    on_changed: Rc<dyn Fn()>,
) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(gtk::glib::markup_escape_text(calendar.name.as_str()))
        .subtitle(calendar_kind)
        .build();
    row.set_title_lines(1);
    row.set_subtitle_lines(1);
    // How the sidebar finds this calendar's row again after a rebuild, to
    // hand focus back to it.
    row.set_widget_name(&row_name(calendar.id));

    let swatch = gtk::DrawingArea::new();
    swatch.set_tooltip_text(Some(calendar.color.as_str()));
    swatch.set_content_width(14);
    swatch.set_content_height(14);
    swatch.set_margin_end(6);
    let color = gtk::gdk::RGBA::parse(calendar.color.as_str())
        .unwrap_or_else(|_| gtk::gdk::RGBA::new(0.2, 0.52, 0.89, 1.0));
    swatch.set_draw_func(move |_, cr, width, height| {
        cr.set_source_rgba(
            color.red() as f64,
            color.green() as f64,
            color.blue() as f64,
            color.alpha() as f64,
        );
        cr.rectangle(0.0, 0.0, width as f64, height as f64);
        let _ = cr.fill();
    });
    row.add_prefix(&swatch);

    let visible_switch = gtk::Switch::builder()
        .active(calendar.visible)
        .valign(gtk::Align::Center)
        .build();
    row.add_suffix(&visible_switch);
    row.set_activatable_widget(Some(&visible_switch));

    let calendar_id = calendar.id;
    visible_switch.connect_state_set(clone!(
        #[strong]
        store,
        #[strong]
        on_changed,
        move |_, state| {
            let write_ok = store.set_calendar_visible(calendar_id, state).is_ok();
            if write_ok {
                on_changed();
            }
            visibility_toggle_applies(write_ok)
        }
    ));

    row
}

/// The widget name of a calendar's row in the list.
pub fn row_name(calendar_id: i64) -> String {
    format!("calendar-{calendar_id}")
}

/// GTK applies a Switch's new state unless `state-set` stops emission. A
/// failed store write must stop, so the switch stays on the value SQLite
/// still has rather than looking flipped while the grid disagrees.
fn visibility_toggle_applies(write_succeeded: bool) -> glib::Propagation {
    if write_succeeded {
        glib::Propagation::Proceed
    } else {
        glib::Propagation::Stop
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_successful_visibility_write_lets_gtk_apply_the_new_state() {
        assert_eq!(visibility_toggle_applies(true), glib::Propagation::Proceed);
    }

    #[test]
    fn a_failed_visibility_write_keeps_the_switch_on_the_stored_value() {
        assert_eq!(visibility_toggle_applies(false), glib::Propagation::Stop);
    }
}
