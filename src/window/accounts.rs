//! Adding, updating and removing accounts: the sign-in dialogs for Google,
//! iCloud, CalDAV and subscriptions, and the Manage Accounts dialog.

use super::*;

/// Toast text for a completed Add. The account is stored before its first sync
/// runs, so a sync failure reports as an added account whose calendars are
/// still empty — not as a failed connection.
fn add_summary(outcome: &Result<SyncOutcome, String>, display_name: &str, noun: &str) -> String {
    match outcome {
        Ok(outcome) => outcome.added_summary(display_name, noun),
        Err(error) => sync::added_but_not_synced(display_name, first_line(error)),
    }
}

pub(super) fn has_accounts(ui: &Rc<Ui>, provider: Provider) -> bool {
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

pub(super) fn open_account_chooser(ui: &Rc<Ui>, welcome: bool) {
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
pub(super) fn open_manage_accounts_dialog(ui: &Rc<Ui>) {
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
        return match sync::status_for_sync_error(error) {
            // A closed laptop, or Wi-Fi that is not back yet. "Needs attention"
            // is what makes that look like an account to add again.
            sync::StatusForSyncError::WillRetry => sync::WILL_RETRY_STATUS.to_string(),
            sync::StatusForSyncError::NeedsAttention => {
                format!("Needs attention: {}", first_line(error))
            }
        };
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

/// Whether a saved server URL is unencrypted HTTP, which the user allowed
/// when they added the account.
fn starts_with_plain_http(server: Option<&str>) -> bool {
    server.is_some_and(|server| {
        server
            .get(..7)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
    })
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
    // An update hides the switch along with the URL, so carry over the
    // consent the account was added with.
    http_row.set_active(starts_with_plain_http(server_hint));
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
    fn updating_the_password_of_an_http_account_keeps_http_allowed() {
        // The hidden switch would otherwise refuse the account's own URL.
        assert!(starts_with_plain_http(Some("http://nas.local:5232/")));
        assert!(starts_with_plain_http(Some("HTTP://nas.local/")));
        assert!(!starts_with_plain_http(Some(
            "https://caldav.fastmail.com/"
        )));
        assert!(!starts_with_plain_http(None));
    }
}
