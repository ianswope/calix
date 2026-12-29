//! Shared reporting type for the Google and CalDAV sync loops.

/// The result of syncing one or more accounts' calendars: how many calendars
/// were fetched and stored successfully, and the names of any that failed.
///
/// A per-calendar fetch error is not a reason to abort the whole sync, but it
/// also isn't a success — carrying the failures separately lets the UI report
/// "X of Y" and name what went stale instead of an unqualified "Synced Y".
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub synced: usize,
    /// At least one calendar or event change committed during this sync.
    pub changed: bool,
    pub failed: Vec<String>,
    /// Accounts that failed as a whole — a missing credential, a rejected
    /// authorization, a discovery error — already rendered as
    /// `"<account>: <reason>"`. Separate from `failed` so the summary can say
    /// which accounts never ran at all, not just which calendars went stale.
    pub failed_accounts: Vec<String>,
}

impl SyncOutcome {
    pub fn record_success(&mut self) {
        self.synced += 1;
    }

    pub fn record_failure(&mut self, calendar: impl Into<String>) {
        self.failed.push(calendar.into());
    }

    pub fn record_account_failure(&mut self, account: impl Into<String>, error: impl Into<String>) {
        self.failed_accounts
            .push(format!("{}: {}", account.into(), error.into()));
    }

    /// Folds another account's outcome into this one, for the multi-account
    /// sync loops.
    pub fn merge(&mut self, other: SyncOutcome) {
        self.synced += other.synced;
        self.changed |= other.changed;
        self.failed.extend(other.failed);
        self.failed_accounts.extend(other.failed_accounts);
    }

    /// Whether a finished sync is worth telling the user about: a manual one
    /// always is, a quiet one only when something went wrong that will not
    /// clear on its own.
    ///
    /// Gated on the same pair of collections [`Self::failure_note`] renders, so
    /// an account that never ran at all — a revoked credential, a password that
    /// is not saved, a discovery error — can't leave every calendar it owns
    /// silently stale. An unreachable account is the exception: the laptop was
    /// closed, or the network is not back, and the next sync retries it.
    pub fn needs_reporting(&self, quiet: bool) -> bool {
        if !quiet {
            return true;
        }
        self.failure_note()
            .is_some_and(|note| failure_kind(&note) != SyncFailureKind::Unreachable)
    }

    /// Whether the failure is a sign-in or password the user has to replace.
    /// A timeout is not one of those, even though the account never synced.
    pub fn needs_the_user(&self) -> bool {
        self.failure_kind_of() == Some(SyncFailureKind::NeedsTheUser)
    }

    pub fn failure_kind_of(&self) -> Option<SyncFailureKind> {
        self.failure_note().as_deref().map(failure_kind)
    }

    /// [`Self::needs_reporting`], for a sync that runs on a timer: whether
    /// this outcome is news given what the last one reported. See
    /// [`failure_is_news`].
    pub fn is_news(&self, quiet: bool, last_reported: Option<&str>) -> bool {
        failure_is_news(quiet, self.failure_note().as_deref(), last_reported)
    }

    /// A trailing clause naming the calendars that failed, or `None` when
    /// everything synced. Callers append it to their success message so a
    /// partial failure never reads as a clean success.
    pub fn failure_note(&self) -> Option<String> {
        let mut notes = Vec::new();
        for account in &self.failed_accounts {
            notes.push(format!("couldn't sync {account}"));
        }
        if !self.failed.is_empty() {
            notes.push(format!(
                "couldn't sync {}: {}",
                self.failed.len(),
                self.failed.join(", ")
            ));
        }
        (!notes.is_empty()).then(|| notes.join(" — "))
    }

    fn with_failure_note(&self, base: String) -> String {
        match self.failure_note() {
            Some(note) => format!("{base} — {note}"),
            None => base,
        }
    }

    /// Toast text for adding an account, e.g.
    /// `Added Work and synced 3 calendar(s)`.
    pub fn added_summary(&self, display_name: &str, noun: &str) -> String {
        self.with_failure_note(format!(
            "Added {display_name} and synced {} {noun}(s)",
            self.synced
        ))
    }

    /// Toast text for a manual/automatic sync across `account_count` accounts,
    /// e.g. `Synced 3 calendar(s) from 1 account(s)`.
    pub fn synced_summary(&self, noun: &str, account_count: usize) -> String {
        self.with_failure_note(format!(
            "Synced {} {noun}(s) from {} account(s)",
            self.synced,
            account_count.saturating_sub(self.failed_accounts.len())
        ))
    }

    /// What to tell the user about this sync. A pass that reached nothing —
    /// the closed-laptop case — gets one calm sentence instead of the raw
    /// transport error and the account name.
    pub fn announcement(&self, noun: &str, account_count: usize) -> String {
        if self.failure_kind_of() == Some(SyncFailureKind::Unreachable)
            && self.synced == 0
            && !self.changed
        {
            return UNREACHABLE_NOTICE.to_string();
        }
        self.synced_summary(noun, account_count)
    }
}

/// Whether a sync's failure (`None` for a clean one) should be announced,
/// given what the last sync of its kind announced.
///
/// A manual sync always is. A quiet one — the pass every quarter hour, and
/// the one after the laptop wakes — reports a failure the user has to fix
/// the first time it appears and then not again until it changes or clears.
/// A sign-in that expired on Monday is said once rather than ninety-six times
/// a day. A machine that was asleep, or a network that is not back yet, is
/// not news: saying so stacks a toast per account and reads as though each
/// one had to be added again. A success after a reported failure is left to
/// the account's own status line, as a quiet success always was.
pub fn failure_is_news(quiet: bool, failure: Option<&str>, last_reported: Option<&str>) -> bool {
    if !quiet {
        return true;
    }
    match failure {
        Some(failure) if failure_kind(failure) != SyncFailureKind::Unreachable => {
            last_reported != Some(failure)
        }
        _ => false,
    }
}

/// What a failed sync is asking for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncFailureKind {
    /// The saved sign-in or password is missing or was rejected.
    NeedsTheUser,
    /// Nothing answered. The laptop was closed, the network is not back yet,
    /// or the request timed out. A later sync can clear it.
    Unreachable,
    /// A calendar failed for some other reason. Worth saying once.
    Other,
}

/// How the account row should describe a recorded sync error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusForSyncError {
    /// Prefix with "Needs attention:" and the error's first line.
    NeedsAttention,
    /// The calm sentence in [`WILL_RETRY_STATUS`]. Not a reason to reconnect.
    WillRetry,
}

/// Shown on the account row while a sync is waiting out a closed laptop or a
/// network that has not come back. Deliberately not "Needs attention".
pub const WILL_RETRY_STATUS: &str = "Couldn't reach the server. Calix will try again.";

/// One toast when a refresh the user asked for could not reach the servers.
/// Quiet syncs do not show this; they retry on their own.
pub const UNREACHABLE_NOTICE: &str = "Couldn't reach your calendars. Calix will try again.";

/// Fast retries after the launch sync or a wake, before the quarter-hour pass
/// takes over. Enough for Wi-Fi to associate after the lid opens.
pub const QUIET_RETRY_LIMIT: u8 = 3;

/// Seconds between those fast retries. The connect timeout is what makes the
/// failed attempt itself take a while; this is the pause after that.
pub const QUIET_RETRY_AFTER_SECS: u32 = 15;

/// A launch, timer, or wake sync should not start while the computer has no
/// network. Running it then fails every account at once.
pub fn automatic_sync_runs(network_available: bool) -> bool {
    network_available
}

/// After a quiet sync that was willing to wait out a network that is still
/// coming back, try again a few times. A routine quarter-hour pass passes
/// `patient: false` and is left alone, so one server that is down is not
/// contacted every few seconds.
///
/// `Some(remaining)` means schedule a retry, and this many fast tries are
/// left afterwards. `None` means do not: one is already waiting, the fast
/// tries are spent, or this pass is not waiting the network out.
pub fn schedule_quiet_retry(patient: bool, retries_left: u8, already_waiting: bool) -> Option<u8> {
    if !patient || already_waiting || retries_left == 0 {
        return None;
    }
    Some(retries_left - 1)
}

/// Classifies `message`, which is either a provider error or the combined
/// failure note. A sign-in problem wins over a timeout sitting next to it, so
/// a mixed result still asks the user to update that account. A keyring that
/// could not be read is checked first: that message mentions the saved
/// password, and reading it as a rejected password is how a daemon hiccup
/// after wake becomes a trip to replace a password that is still valid.
pub fn failure_kind(message: &str) -> SyncFailureKind {
    if contains_any(message, KEYRING_MARKERS) {
        SyncFailureKind::Unreachable
    } else if contains_any(message, USER_ACTION_MARKERS) {
        SyncFailureKind::NeedsTheUser
    } else if contains_any(message, UNREACHABLE_MARKERS) {
        SyncFailureKind::Unreachable
    } else {
        SyncFailureKind::Other
    }
}

pub fn status_for_sync_error(error: &str) -> StatusForSyncError {
    match failure_kind(error) {
        SyncFailureKind::Unreachable => StatusForSyncError::WillRetry,
        SyncFailureKind::NeedsTheUser | SyncFailureKind::Other => {
            StatusForSyncError::NeedsAttention
        }
    }
}

/// Phrases the providers already use when only the user can fix the account.
/// Matched case-insensitively against the whole message. "saved password" on
/// its own is not one of them: the keyring error says the saved password is
/// probably still valid.
const USER_ACTION_MARKERS: &[&str] = &[
    "update sign-in",
    "update password",
    "sign-in expired",
    "no saved password",
    "no saved app-specific password",
    "missing saved password",
    "no saved sign-in",
    "saved sign-in",
    "rejected the saved credential",
    "401 unauthorized",
    "reconnect",
    "remove and re-add",
    "refresh token",
    "oauth client",
];

/// The secret service not answering. Distinct from a password the server
/// rejected, and common in the moment after the machine wakes.
const KEYRING_MARKERS: &[&str] = &["system keyring", "no default store"];

/// Phrases that mean the machine could not reach a server. A closed laptop
/// produces these, and so does Wi-Fi that has not associated yet.
const UNREACHABLE_MARKERS: &[&str] = &[
    "network error",
    "network is unreachable",
    "error sending request",
    "timed out",
    "timeout",
    "took too long",
    "name resolution",
    "dns error",
    "connection refused",
    "connection reset",
    "connection closed",
    "connection aborted",
    "broken pipe",
    "no route to host",
    "couldn't access the system keyring",
    // oauth2's `RequestTokenError::Request`, which is the network failure,
    // displays as this and nothing else. It is not Google rejecting the account.
    "request failed",
];

fn contains_any(message: &str, markers: &[&str]) -> bool {
    let lower = message.to_ascii_lowercase();
    markers.iter().any(|marker| lower.contains(marker))
}

/// Toast text for an account that connected and was saved, but whose first
/// sync failed.
///
/// The account row and its secret are already written by this point, so
/// reporting a bare "connect failed" would hide a real account the user can
/// see in the sidebar and sync by hand.
pub fn added_but_not_synced(display_name: &str, error: &str) -> String {
    format!("Added {display_name}, but the first sync failed: {error}")
}

/// Syncs every account, isolating failures to the account that caused them.
///
/// A missing credential or an account-level network error must not abandon the
/// accounts after it: the account lists are ordered by display name, so an
/// early failure would otherwise starve the same accounts on every automatic
/// pass. `name` supplies the user-facing account name for the report — the
/// per-account errors themselves must not repeat it.
pub fn sync_accounts<A>(
    accounts: &[A],
    name: impl Fn(&A) -> String,
    sync_one: impl Fn(&A) -> Result<SyncOutcome, String>,
) -> SyncOutcome {
    let mut outcome = SyncOutcome::default();
    for account in accounts {
        let name = name(account);
        match sync_one(account) {
            Ok(account_outcome) => outcome.merge(account_outcome),
            Err(error) => {
                eprintln!("calix: failed to sync account {name}: {error}");
                outcome.record_account_failure(name, error);
            }
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merging_accounts_keeps_changes_from_either_account() {
        let mut outcome = SyncOutcome::default();
        outcome.merge(SyncOutcome {
            changed: true,
            ..SyncOutcome::default()
        });
        assert!(outcome.changed);
        outcome.merge(SyncOutcome::default());
        assert!(outcome.changed);
    }

    /// Two accounts, the first of which fails outright.
    fn sync_two_accounts() -> SyncOutcome {
        sync_accounts(
            &["Broken", "Working"],
            |account| (*account).to_string(),
            |account| {
                if *account == "Broken" {
                    return Err("missing saved password".to_string());
                }
                let mut outcome = SyncOutcome::default();
                outcome.record_success();
                outcome.record_success();
                Ok(outcome)
            },
        )
    }

    #[test]
    fn a_failed_first_sync_still_reports_the_account_as_added() {
        assert_eq!(
            added_but_not_synced("Work", "the server took too long to respond"),
            "Added Work, but the first sync failed: the server took too long to respond"
        );
    }

    #[test]
    fn a_broken_account_does_not_stop_the_accounts_after_it() {
        let outcome = sync_two_accounts();
        assert_eq!(outcome.synced, 2);
    }

    #[test]
    fn a_broken_account_is_recorded_with_its_reason() {
        let outcome = sync_two_accounts();
        assert_eq!(
            outcome.failed_accounts,
            vec!["Broken: missing saved password".to_string()]
        );
    }

    #[test]
    fn a_failed_account_is_named_in_the_summary_and_left_out_of_the_count() {
        let outcome = sync_two_accounts();
        assert_eq!(
            outcome.synced_summary("calendar", 2),
            "Synced 2 calendar(s) from 1 account(s) \
             — couldn't sync Broken: missing saved password"
        );
    }

    #[test]
    fn account_and_calendar_failures_are_reported_side_by_side() {
        let mut outcome = SyncOutcome::default();
        outcome.record_success();
        outcome.record_failure("Birthdays");
        outcome.record_account_failure("Personal", "the server took too long to respond");
        assert_eq!(
            outcome.failure_note().as_deref(),
            Some(
                "couldn't sync Personal: the server took too long to respond \
                 — couldn't sync 1: Birthdays"
            )
        );
    }

    #[test]
    fn a_quiet_sync_reports_an_account_that_failed_as_a_whole() {
        let outcome = sync_two_accounts();
        assert!(outcome.failed.is_empty(), "no calendar failed on its own");
        assert!(outcome.needs_reporting(true));
    }

    #[test]
    fn a_quiet_sync_reports_a_calendar_that_went_stale() {
        let mut outcome = SyncOutcome::default();
        outcome.record_success();
        outcome.record_failure("Birthdays");
        assert!(outcome.needs_reporting(true));
    }

    #[test]
    fn a_quiet_sync_stays_quiet_when_everything_synced() {
        let mut outcome = SyncOutcome::default();
        outcome.record_success();
        assert!(!outcome.needs_reporting(true));
    }

    #[test]
    fn a_manual_sync_reports_even_a_clean_run() {
        let mut outcome = SyncOutcome::default();
        outcome.record_success();
        assert!(outcome.needs_reporting(false));
    }

    #[test]
    fn a_quiet_failure_is_news_the_first_time_it_appears() {
        assert!(failure_is_news(true, Some("sign-in expired"), None));
    }

    #[test]
    fn the_same_failure_next_quarter_hour_is_not_news() {
        assert!(!failure_is_news(
            true,
            Some("sign-in expired"),
            Some("sign-in expired")
        ));
    }

    #[test]
    fn a_different_problem_the_user_must_fix_is_news() {
        assert!(failure_is_news(
            true,
            Some("no saved password — open Accounts and choose Update password"),
            Some("your Google sign-in expired — open Accounts and choose Update sign-in")
        ));
    }

    #[test]
    fn a_network_failure_after_a_sign_in_problem_is_not_news() {
        // Waking the laptop must not repeat, or replace, the sign-in warning
        // with a timeout toast.
        assert!(!failure_is_news(
            true,
            Some("network error: connection timed out"),
            Some("your Google sign-in expired — open Accounts and choose Update sign-in")
        ));
    }

    #[test]
    fn a_quiet_sync_says_nothing_when_the_laptop_was_closed() {
        let mut outcome = SyncOutcome::default();
        outcome.record_account_failure(
            "Work",
            "error sending request for url (https://caldav.example/): operation timed out",
        );
        outcome.record_account_failure(
            "Home",
            "couldn't download the calendar: error sending request for url (https://example.com/holidays.ics): operation timed out",
        );
        assert_eq!(
            outcome.failure_kind_of(),
            Some(SyncFailureKind::Unreachable)
        );
        assert!(!outcome.needs_the_user());
        assert!(!outcome.needs_reporting(true));
        assert!(!outcome.is_news(true, None));
        assert_eq!(outcome.announcement("calendar", 2), UNREACHABLE_NOTICE);
    }

    #[test]
    fn a_rejected_sign_in_on_a_quiet_sync_still_asks_the_user() {
        let mut outcome = SyncOutcome::default();
        outcome.record_account_failure(
            "Work",
            "your Google sign-in expired — open Accounts and choose Update sign-in",
        );
        assert_eq!(
            outcome.failure_kind_of(),
            Some(SyncFailureKind::NeedsTheUser)
        );
        assert!(outcome.needs_the_user());
        assert!(outcome.is_news(true, None));
        assert!(outcome.needs_reporting(true));
    }

    #[test]
    fn a_closed_laptop_does_not_read_as_an_account_to_reconnect() {
        for message in [
            "error sending request for url (https://www.googleapis.com/calendar/v3/users/me/calendarList): operation timed out",
            "network error: tcp connect error: Network is unreachable (os error 101)",
            "couldn't download the calendar: error sending request for url (https://example.com/cal.ics): dns error: failed to lookup address information: Temporary failure in name resolution",
            "couldn't access the system keyring: No keyring daemon available",
            "couldn't read the saved password from the system keyring: No keyring daemon available. The stored password is probably still valid",
            "Google rejected the request: Request failed",
            "the server took too long to respond",
        ] {
            assert_eq!(
                failure_kind(message),
                SyncFailureKind::Unreachable,
                "{message}"
            );
            assert_eq!(
                status_for_sync_error(message),
                StatusForSyncError::WillRetry,
                "{message}"
            );
        }
    }

    #[test]
    fn a_rejected_credential_still_needs_the_user() {
        for message in [
            "your Google sign-in expired — open Accounts and choose Update sign-in",
            "no saved sign-in — open Accounts and choose Update sign-in",
            "no saved app-specific password — open Accounts and choose Update password",
            "no saved password — open Accounts and choose Update password",
            "missing saved password",
            "CalDAV rejected the saved credential (401 Unauthorized). Generate a new app-specific password at account.apple.com and reconnect the account",
            "Google API error (401 Unauthorized): invalid credentials",
            "no server address — remove and re-add the account",
            "Google didn't return a refresh token — try disconnecting and reconnecting",
            "Google didn't accept the OAuth client ID or secret — check them in Connect an account",
        ] {
            assert_eq!(
                failure_kind(message),
                SyncFailureKind::NeedsTheUser,
                "{message}"
            );
            assert_eq!(
                status_for_sync_error(message),
                StatusForSyncError::NeedsAttention,
                "{message}"
            );
        }
    }

    #[test]
    fn a_sign_in_problem_beside_a_timeout_still_needs_the_user() {
        let mut outcome = SyncOutcome::default();
        outcome.record_account_failure("Work", "operation timed out");
        outcome.record_account_failure(
            "Personal",
            "your Google sign-in expired — open Accounts and choose Update sign-in",
        );
        assert_eq!(
            outcome.failure_kind_of(),
            Some(SyncFailureKind::NeedsTheUser)
        );
        assert!(outcome.needs_the_user());
    }

    #[test]
    fn a_calendar_that_failed_on_its_own_is_still_said_once() {
        let mut outcome = SyncOutcome::default();
        outcome.record_success();
        outcome.record_failure("Birthdays");
        assert_eq!(outcome.failure_kind_of(), Some(SyncFailureKind::Other));
        assert!(outcome.is_news(true, None));
        assert!(!outcome.needs_the_user());
    }

    #[test]
    fn a_server_error_is_not_treated_as_the_laptop_being_closed() {
        assert_eq!(failure_kind("CalDAV error (503): "), SyncFailureKind::Other);
        assert_eq!(
            failure_kind("Google API error (500 Internal Server Error): "),
            SyncFailureKind::Other
        );
    }

    #[test]
    fn an_automatic_sync_waits_while_the_network_is_down() {
        assert!(!automatic_sync_runs(false));
        assert!(automatic_sync_runs(true));
    }

    #[test]
    fn a_wake_sync_retries_while_tries_remain_and_a_routine_one_does_not() {
        assert_eq!(schedule_quiet_retry(true, 3, false), Some(2));
        assert_eq!(schedule_quiet_retry(true, 1, false), Some(0));
        assert_eq!(schedule_quiet_retry(true, 0, false), None);
        // The other providers failing in the same pass must not stack retries.
        assert_eq!(schedule_quiet_retry(true, 2, true), None);
        // The quarter-hour pass is not patient. A server that is down waits
        // for the next one.
        assert_eq!(schedule_quiet_retry(false, 3, false), None);
    }

    #[test]
    fn a_manual_sync_still_reports_an_unreachable_failure() {
        assert!(failure_is_news(
            false,
            Some("operation timed out"),
            Some("operation timed out")
        ));
    }

    #[test]
    fn a_quiet_success_is_never_news_even_after_a_failure() {
        assert!(!failure_is_news(true, None, Some("sign-in expired")));
    }

    #[test]
    fn a_failure_that_cleared_and_came_back_is_news_again() {
        // The success in between reset what was last reported.
        assert!(failure_is_news(true, Some("sign-in expired"), None));
    }

    #[test]
    fn a_manual_sync_always_reports() {
        assert!(failure_is_news(false, None, None));
        assert!(failure_is_news(
            false,
            Some("sign-in expired"),
            Some("sign-in expired")
        ));
    }

    #[test]
    fn an_outcome_is_news_by_its_failure_note() {
        let mut outcome = SyncOutcome::default();
        outcome.record_account_failure("Work", "sign-in expired");
        let note = outcome.failure_note();
        assert!(outcome.is_news(true, None));
        assert!(!outcome.is_news(true, note.as_deref()));
    }

    #[test]
    fn a_clean_sync_has_no_failure_note() {
        let mut outcome = SyncOutcome::default();
        outcome.record_success();
        outcome.record_success();
        assert_eq!(outcome.synced, 2);
        assert_eq!(outcome.failure_note(), None);
    }

    #[test]
    fn a_partial_failure_names_the_stale_calendars() {
        let mut outcome = SyncOutcome::default();
        outcome.record_success();
        outcome.record_failure("Work");
        outcome.record_failure("Birthdays");
        assert_eq!(outcome.synced, 1);
        assert_eq!(
            outcome.failure_note().as_deref(),
            Some("couldn't sync 2: Work, Birthdays")
        );
    }

    #[test]
    fn merge_combines_counts_and_failures_across_accounts() {
        let mut first = SyncOutcome::default();
        first.record_success();
        first.record_failure("Shared");
        let mut second = SyncOutcome::default();
        second.record_success();
        second.record_success();
        first.merge(second);
        assert_eq!(first.synced, 3);
        assert_eq!(first.failed, vec!["Shared".to_string()]);
    }

    #[test]
    fn summaries_stay_clean_when_nothing_failed() {
        let mut outcome = SyncOutcome::default();
        outcome.record_success();
        outcome.record_success();
        outcome.record_success();
        assert_eq!(
            outcome.added_summary("Work", "calendar"),
            "Added Work and synced 3 calendar(s)"
        );
        assert_eq!(
            outcome.synced_summary("iCloud calendar", 1),
            "Synced 3 iCloud calendar(s) from 1 account(s)"
        );
    }

    #[test]
    fn summaries_call_out_partial_failures() {
        let mut outcome = SyncOutcome::default();
        outcome.record_success();
        outcome.record_failure("Work");
        assert_eq!(
            outcome.added_summary("Home", "calendar"),
            "Added Home and synced 1 calendar(s) — couldn't sync 1: Work"
        );
        assert_eq!(
            outcome.synced_summary("calendar", 2),
            "Synced 1 calendar(s) from 2 account(s) — couldn't sync 1: Work"
        );
    }
}
