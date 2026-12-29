//! Running syncs for connected accounts and reporting how they went.

use super::*;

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
pub(super) struct AccountActivity {
    syncing: [Cell<bool>; provider::ALL.len()],
    signing_in: Cell<bool>,
    sync_refresh_pending: Cell<bool>,
    /// The failure the last sync of each provider announced, if any, so the
    /// quarter-hourly pass can tell a standing failure from a new one — see
    /// [`sync::failure_is_news`]. An unreachable failure is not stored here:
    /// it was not announced, and it must not crowd out a sign-in problem.
    last_reported: [RefCell<Option<String>>; provider::ALL.len()],
    /// Fast retries left for a launch or wake pass. Refilled when a server
    /// answers or the network comes back.
    quiet_retries_left: Cell<u8>,
    quiet_retry_waiting: Cell<bool>,
    /// The launch sync and the sync after wake. A routine quarter-hour pass
    /// is not patient, so a server that is down is not contacted every few
    /// seconds.
    patient: Cell<bool>,
    /// Bumped to cancel a retry that a later success made unnecessary.
    quiet_retry_generation: Cell<u32>,
    /// One "couldn't reach your calendars" toast at a time. A refresh while
    /// offline used to add one sticky toast per provider.
    unreachable_announced: Cell<bool>,
}

impl Default for AccountActivity {
    fn default() -> Self {
        Self {
            syncing: Default::default(),
            signing_in: Cell::new(false),
            sync_refresh_pending: Cell::new(false),
            last_reported: Default::default(),
            quiet_retries_left: Cell::new(sync::QUIET_RETRY_LIMIT),
            quiet_retry_waiting: Cell::new(false),
            patient: Cell::new(false),
            quiet_retry_generation: Cell::new(0),
            unreachable_announced: Cell::new(false),
        }
    }
}

impl AccountActivity {
    /// Only the first changed result schedules a refresh. The short delay
    /// combines nearby completions without waiting for a slower provider.
    pub(super) fn queue_sync_refresh(&self, changed: bool) -> bool {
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

    pub(super) fn begin_patient(&self) {
        self.patient.set(true);
    }

    /// The network came back, or a retry is being replaced by a sync now.
    /// Cancels a fast retry that has not fired yet.
    pub(super) fn refill_quiet_retries(&self) {
        self.quiet_retries_left.set(sync::QUIET_RETRY_LIMIT);
        self.quiet_retry_waiting.set(false);
        self.quiet_retry_generation
            .set(self.quiet_retry_generation.get().wrapping_add(1));
    }

    /// A provider got a response, or failed for a reason that is not the
    /// network. Stop waiting the wake out.
    fn note_server_answered(&self) {
        self.patient.set(false);
        self.refill_quiet_retries();
    }

    /// `true` means the caller should start one fast retry. A second provider
    /// failing in the same pass does not stack another.
    fn take_quiet_retry(&self) -> bool {
        let Some(remaining) = sync::schedule_quiet_retry(
            self.patient.get(),
            self.quiet_retries_left.get(),
            self.quiet_retry_waiting.get(),
        ) else {
            // Spent. A later quarter-hour pass must not inherit this and
            // start retrying a server that is simply down.
            if self.patient.get() && !self.quiet_retry_waiting.get() {
                self.patient.set(false);
            }
            return false;
        };
        self.quiet_retries_left.set(remaining);
        self.quiet_retry_waiting.set(true);
        true
    }

    /// Claims the interactive sign-in. `false` means one is already open.
    ///
    /// Only the Google flow needs this: it hands off to a browser with no
    /// dialog left on screen, so without a guard a second click starts a
    /// second OAuth round-trip and a second redirect listener.
    pub(super) fn start_sign_in(&self) -> bool {
        !self.signing_in.replace(true)
    }

    pub(super) fn finish_sign_in(&self) {
        self.signing_in.set(false);
    }
}

/// Points the one Refresh control at what is actually happening. Called
/// whenever a sync starts or ends, whichever way it ended.
/// Toasts the result of a sync. A failure that needs the user — an expired
/// sign-in, a changed password — stays up until dismissed and carries a button
/// to the Accounts dialog, where Update sign-in lives; a toast that faded after
/// five seconds while nobody was at the machine told them nothing.
///
/// A failure that is only the network gets one short-lived sentence and no
/// Accounts button, however many providers failed. That pile, each one
/// sticky, is what a closed laptop used to look like.
fn announce_sync(ui: &Rc<Ui>, message: &str, needs_the_user: bool) {
    let unreachable = message == sync::UNREACHABLE_NOTICE
        || sync::failure_kind(message) == sync::SyncFailureKind::Unreachable;
    if unreachable {
        if ui.activity.unreachable_announced.replace(true) {
            return;
        }
        let toast = plain_toast(sync::UNREACHABLE_NOTICE);
        toast.connect_dismissed(clone!(
            #[weak]
            ui,
            move |_| ui.activity.unreachable_announced.set(false)
        ));
        ui.toast_overlay.add_toast(toast);
        return;
    }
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

pub(super) fn update_refresh_affordance(ui: &Rc<Ui>) {
    let busy = ui.activity.any_sync_in_flight();
    ui.refresh_accounts_button.set_sensitive(!busy);
    ui.refresh_accounts_button.set_tooltip_text(Some(if busy {
        "Refreshing connected accounts…"
    } else {
        "Refresh all connected accounts"
    }));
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

pub(super) fn record_sync_result(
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

/// Syncs every connected Google account. The network work runs on a
/// background thread; the thread opens its own SQLite connection because
/// `Store` wraps a `rusqlite::Connection`, which is not `Send`.
/// Fires a quiet background sync for every provider that has a connected
/// account and isn't already syncing. Shared by the quarter-hour timer and
/// the sync after a local edit. Does not retry a network failure in a hurry:
/// that server can wait for the next pass.
pub(super) fn sync_connected_accounts(ui: &Rc<Ui>) {
    begin_automatic_sync(ui, false);
}

/// The sync at launch, after wake, and when the network comes back. If it
/// cannot reach anyone, it tries again a few times without saying so. Wi-Fi
/// is often still associating in that moment.
pub(super) fn sync_connected_accounts_patient(ui: &Rc<Ui>) {
    begin_automatic_sync(ui, true);
}

/// The network just became available. Any fast-retry budget a closed laptop
/// used up starts over, and a retry that was still waiting is replaced by
/// this sync.
pub(super) fn sync_when_network_returns(ui: &Rc<Ui>) {
    ui.activity.refill_quiet_retries();
    begin_automatic_sync(ui, true);
}

fn begin_automatic_sync(ui: &Rc<Ui>, patient: bool) {
    if patient {
        ui.activity.begin_patient();
    }
    // Starting while the machine is offline fails every account at once.
    // The network monitor runs the sync when a connection is back.
    if !sync::automatic_sync_runs(network_is_available()) {
        return;
    }
    sync_connected_accounts_mode(ui, true);
}

fn network_is_available() -> bool {
    gio::NetworkMonitor::default().is_network_available()
}

pub(super) fn sync_connected_accounts_with_reporting(ui: &Rc<Ui>) {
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
/// `quiet` suppresses the success toast, and a network failure, so automatic
/// syncs don't nag. A sign-in or password problem is still surfaced. Manual
/// clicks pass `false`.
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
                        let failure = outcome.failure_note();
                        report_sync_result(
                            &ui,
                            provider,
                            quiet,
                            &outcome.announcement(provider.calendar_noun, account_count),
                            failure.as_deref(),
                        );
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
                        report_sync_result(&ui, provider, quiet, &message, Some(&message));
                    }
                }

                ui.activity.finish_sync(provider);
                update_refresh_affordance(&ui);
                glib::ControlFlow::Break
            }
        ),
    );
}

/// Announces `announcement` when it is news, and decides whether a quiet
/// network failure should try again soon.
fn report_sync_result(
    ui: &Rc<Ui>,
    provider: Provider,
    quiet: bool,
    announcement: &str,
    failure: Option<&str>,
) {
    let kind = failure.map(sync::failure_kind);
    let last_reported = ui.activity.last_reported(provider);
    if sync::failure_is_news(quiet, failure, last_reported.as_deref()) {
        announce_sync(
            ui,
            announcement,
            kind == Some(sync::SyncFailureKind::NeedsTheUser),
        );
    }
    if kind == Some(sync::SyncFailureKind::Unreachable) {
        schedule_quiet_retry(ui, quiet);
        return;
    }
    ui.activity.note_server_answered();
    ui.activity
        .set_last_reported(provider, failure.map(str::to_string));
}

fn schedule_quiet_retry(ui: &Rc<Ui>, quiet: bool) {
    if !quiet || !ui.activity.take_quiet_retry() {
        return;
    }
    let generation = ui.activity.quiet_retry_generation.get();
    glib::timeout_add_seconds_local(
        sync::QUIET_RETRY_AFTER_SECS,
        clone!(
            #[weak]
            ui,
            #[upgrade_or]
            glib::ControlFlow::Break,
            move || {
                if ui.activity.quiet_retry_generation.get() != generation {
                    return glib::ControlFlow::Break;
                }
                ui.activity.quiet_retry_waiting.set(false);
                begin_automatic_sync(&ui, true);
                glib::ControlFlow::Break
            }
        ),
    );
}

pub(super) fn sync_google_accounts(ui: &Rc<Ui>, quiet: bool) {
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

pub(super) fn sync_icloud_accounts(ui: &Rc<Ui>, quiet: bool) {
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

pub(super) fn sync_caldav_accounts(ui: &Rc<Ui>, quiet: bool) {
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

pub(super) fn sync_webcal_accounts(ui: &Rc<Ui>, quiet: bool) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_syncs_do_not_queue_a_refresh() {
        assert!(!AccountActivity::default().queue_sync_refresh(false));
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
    fn a_wake_sync_retries_a_few_times_and_then_stops() {
        let activity = AccountActivity::default();
        activity.begin_patient();

        assert!(activity.take_quiet_retry());
        assert!(activity.quiet_retry_waiting.get());
        assert!(
            !activity.take_quiet_retry(),
            "a second provider failing in the same pass must not stack a retry"
        );
        assert!(activity.patient.get());

        activity.quiet_retry_waiting.set(false);
        assert!(activity.take_quiet_retry());
        activity.quiet_retry_waiting.set(false);
        assert!(activity.take_quiet_retry());
        activity.quiet_retry_waiting.set(false);
        assert!(
            !activity.take_quiet_retry(),
            "three fast tries, then the quarter-hour pass"
        );
        assert!(!activity.patient.get());
    }

    #[test]
    fn a_routine_sync_does_not_fast_retry_an_unreachable_account() {
        let activity = AccountActivity::default();
        assert!(!activity.take_quiet_retry());
        assert!(!activity.patient.get());
    }

    #[test]
    fn a_server_that_answered_cancels_the_wake_retries() {
        let activity = AccountActivity::default();
        activity.begin_patient();
        assert!(activity.take_quiet_retry());
        let generation = activity.quiet_retry_generation.get();

        activity.note_server_answered();

        assert!(!activity.patient.get());
        assert!(!activity.quiet_retry_waiting.get());
        assert_ne!(activity.quiet_retry_generation.get(), generation);
        assert_eq!(activity.quiet_retries_left.get(), sync::QUIET_RETRY_LIMIT);
    }

    #[test]
    fn the_network_coming_back_refills_the_fast_retries() {
        let activity = AccountActivity::default();
        activity.begin_patient();
        assert!(activity.take_quiet_retry());
        activity.quiet_retries_left.set(0);

        activity.refill_quiet_retries();

        assert_eq!(activity.quiet_retries_left.get(), sync::QUIET_RETRY_LIMIT);
        assert!(!activity.quiet_retry_waiting.get());
    }

    #[test]
    fn a_second_interactive_sign_in_is_refused_while_one_is_open() {
        let activity = AccountActivity::default();

        assert!(activity.start_sign_in());
        assert!(!activity.start_sign_in());

        activity.finish_sign_in();
        assert!(activity.start_sign_in());
    }
}
