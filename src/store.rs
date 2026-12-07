use crate::recurrence::Frequency;
use chrono::{DateTime, Duration, Local, NaiveDate, NaiveTime, SecondsFormat, Timelike, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// A foldable group in the sidebar's calendar list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarGroup {
    Account(i64),
    Local,
}

impl SidebarGroup {
    fn key(self) -> String {
        match self {
            SidebarGroup::Account(id) => format!("account:{id}"),
            SidebarGroup::Local => "local".to_string(),
        }
    }
}

const FOLDED_SIDEBAR_GROUPS_KEY: &str = "sidebar_folded_groups";

/// Someone invited to an event. Attendee lists are read-only here: they come
/// from the remote provider, so they live outside [`EventDraft`] and a local
/// edit leaves them untouched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Attendee {
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Invitation response, normalized across providers to one of `accepted`,
    /// `declined`, `tentative`, or `pending`. `None` when the provider didn't
    /// say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// This attendee represents the connected account's user.
    #[serde(default)]
    pub is_self: bool,
}

impl Attendee {
    /// The name to show, falling back to the email when the provider sent no
    /// display name.
    pub fn label(&self) -> &str {
        match self.name.as_deref() {
            Some(name) if !name.trim().is_empty() => name,
            _ => &self.email,
        }
    }
}

/// The first instant of `date` in the local timezone, for turning a
/// `NaiveDate` range (as used by the calendar grids) into the `DateTime` range
/// `events_between` expects. Delegates to [`crate::date_util::local_day_start`],
/// which has an explicit policy for civil dates whose midnight was skipped or
/// repeated by a DST transition instead of panicking.
pub fn day_start(date: NaiveDate) -> DateTime<Local> {
    crate::date_util::local_day_start(date)
}

#[derive(Clone)]
pub struct Event {
    pub id: i64,
    pub calendar_id: i64,
    pub calendar_name: String,
    pub calendar_color: String,
    pub account_provider: Option<String>,
    pub account_provider_id: Option<String>,
    pub account_token_key: Option<String>,
    pub google_calendar_id: Option<String>,
    pub title: String,
    pub start: DateTime<Local>,
    pub end: DateTime<Local>,
    pub all_day: bool,
    pub location: Option<String>,
    pub notes: Option<String>,
    pub google_event_id: Option<String>,
    pub icloud_event_id: Option<String>,
    /// CalDAV server base URL for a generic `caldav` event's account; `None`
    /// for google, icloud, and local events.
    pub account_server_url: Option<String>,
    /// How the event repeats; `None` for a one-off. Synced events arrive
    /// server-expanded (each occurrence a separate one-off row), so this is set
    /// only on locally-authored recurring events.
    pub recurrence: Option<Frequency>,
    /// Desktop-alert lead time in minutes before the start; `None` = no
    /// alert. Local to this machine — never pushed to Google/CalDAV, and the
    /// sync upserts leave it alone so it survives re-syncs.
    pub reminder_minutes: Option<i64>,
    pub additional_reminders: Vec<i64>,
    /// Everyone invited, as last seen on the provider. Empty for local events
    /// and for remote events with no invitees.
    pub attendees: Vec<Attendee>,
    /// The local series this event is one occurrence of. Set on an expanded
    /// occurrence and on a stored exception; `None` on the series itself and
    /// on an ordinary event.
    pub instance_of: Option<i64>,
    /// The occurrence this row replaces. It stays put when that occurrence is
    /// moved, so the series can tell which date the exception stands in for.
    pub original_start: Option<DateTime<Local>>,
    /// A skipped occurrence. The row exists so the series knows to leave that
    /// date out; it is not itself an event on the grid.
    pub cancelled: bool,
}

/// Fields for creating or updating an event; `id`/`calendar_id` are handled
/// separately since callers building this don't yet know or can't change
/// them.
///
/// `PartialEq` is what lets undo tell "the row still holds what I wrote" from
/// "something changed it since" — see [`crate::undo`].
#[derive(Clone, Debug, PartialEq)]
pub struct EventDraft {
    pub title: String,
    pub start: DateTime<Local>,
    pub end: DateTime<Local>,
    pub all_day: bool,
    pub location: Option<String>,
    pub notes: Option<String>,
    pub recurrence: Option<Frequency>,
    pub reminder_minutes: Option<i64>,
    pub additional_reminders: Vec<i64>,
    /// Invitees to send with a remote event. Local calendars retain these as
    /// event metadata but cannot deliver invitations.
    pub attendees: Vec<Attendee>,
    /// Set when this draft is one occurrence of a local series. `None` on the
    /// series itself and on an ordinary event.
    pub instance_of: Option<i64>,
    /// Which occurrence of `instance_of` this draft replaces.
    pub original_start: Option<DateTime<Local>>,
    /// This occurrence was removed from the series.
    pub cancelled: bool,
}

/// What [`Store::save_occurrence`] wrote, so the caller can record an undo
/// entry that round-trips through the same row.
#[derive(Clone, Debug, PartialEq)]
pub struct OccurrenceSaved {
    pub id: i64,
    /// The exception row's fields before this save, when one already existed.
    pub previous: Option<EventDraft>,
    /// The fields now stored, including which series and occurrence they belong to.
    pub written: EventDraft,
}

impl Event {
    /// This event's editable fields, as a draft that would rewrite it
    /// unchanged. The seam between a stored row and a write of that row: undo
    /// compares against it, and an edit starts from it.
    pub fn draft(&self) -> EventDraft {
        EventDraft {
            title: self.title.clone(),
            start: self.start,
            end: self.end,
            all_day: self.all_day,
            location: self.location.clone(),
            notes: self.notes.clone(),
            recurrence: self.recurrence,
            reminder_minutes: self.reminder_minutes,
            additional_reminders: self.additional_reminders.clone(),
            attendees: self.attendees.clone(),
            instance_of: self.instance_of,
            original_start: self.original_start,
            cancelled: self.cancelled,
        }
    }
}

#[derive(Clone)]
pub struct Account {
    pub id: i64,
    /// `google`, `icloud`, `caldav`, or `webcal` — which sync path and keyring
    /// key scheme this account uses. A subscription has no keyring entry.
    pub provider: String,
    pub provider_account_id: String,
    pub display_name: String,
    pub token_key: String,
    /// CalDAV server base URL, or the fetch URL of a `webcal` subscription.
    /// `None` for google and icloud.
    pub server_url: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_sync_error: Option<String>,
}

impl Account {
    /// How to name this account to the user. Appends the provider's own id only
    /// when it says something the display name doesn't. Google names an account
    /// after its primary calendar, whose summary is normally the same address as
    /// its id, and CalDAV names one "<username> (<host>)" around the id, so in
    /// both cases the parenthetical would only repeat what's already there.
    pub fn label(&self) -> String {
        // The subscription's id is the full link. Putting it next to the
        // calendar name only repeats a URL the account row already stores.
        if self.provider == "webcal" {
            let name = self.display_name.trim();
            if name.is_empty() {
                return self.provider_account_id.trim().to_string();
            }
            return name.to_string();
        }
        let name = self.display_name.trim();
        let id = self.provider_account_id.trim();
        if name.is_empty() {
            return id.to_string();
        }
        if id.is_empty() || name.to_lowercase().contains(&id.to_lowercase()) {
            return name.to_string();
        }
        format!("{name} ({id})")
    }
}

#[derive(Clone)]
pub struct Calendar {
    pub id: i64,
    pub name: String,
    pub color: String,
    pub visible: bool,
    pub google_calendar_id: Option<String>,
    pub icloud_calendar_id: Option<String>,
}

#[derive(Clone)]
pub struct CalendarConnection {
    pub id: i64,
    pub name: String,
    pub provider: Option<String>,
    pub provider_account_id: Option<String>,
    pub token_key: Option<String>,
    pub google_calendar_id: Option<String>,
    pub icloud_calendar_id: Option<String>,
    pub visible: bool,
    /// CalDAV server base URL for generic `caldav` calendars; `None` otherwise.
    pub server_url: Option<String>,
}

pub struct Store {
    conn: Connection,
    sync_revision: Cell<u64>,
    /// The highest `local_write` stamp when this connection's sync began
    /// fetching. `None` outside a sync, where nothing is held back.
    sync_mark: Cell<Option<i64>>,
}

impl Store {
    /// Connection-local generation of committed sync changes. Account health
    /// writes do not advance it; callers compare before/after an account sync.
    /// Marks the moment a sync starts downloading. What it then writes skips
    /// any row this device wrote after that: the download predates the
    /// write, so the write is newer than anything in it, and the next sync
    /// fetches it back from the provider anyway.
    pub(crate) fn begin_sync_fetch(&self) {
        let mark = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(local_write), 0) FROM events",
                [],
                |row| row.get(0),
            )
            .unwrap_or(i64::MAX);
        self.sync_mark.set(Some(mark));
    }

    /// The stamp a sync may overwrite up to.
    fn sync_mark(&self) -> i64 {
        self.sync_mark.get().unwrap_or(i64::MAX)
    }

    /// Records that this device just wrote row `id`, newer than any sync
    /// already downloading. See [`Self::begin_sync_fetch`].
    pub(crate) fn stamp_local_write(&self, id: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE events
             SET local_write = (SELECT COALESCE(MAX(local_write), 0) + 1 FROM events)
             WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    pub(crate) fn sync_revision(&self) -> u64 {
        self.sync_revision.get()
    }

    /// Apply an already-fetched batch atomically. Never perform network I/O in
    /// `write`: this holds SQLite's writer lock. RAII rolls back on errors and
    /// panics; only a successful commit can advance the sync generation.
    pub(crate) fn sync_batch<T>(
        &self,
        write: impl FnOnce() -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let transaction = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let before = self.conn.total_changes();
        let result = write()?;
        let changed = self.conn.total_changes() != before;
        transaction.commit()?;
        if changed {
            self.sync_revision
                .set(self.sync_revision.get().wrapping_add(1));
        }
        Ok(result)
    }

    /// Runs a local write that takes several statements as one: all of it
    /// lands or none of it does. Inside a transaction already under way it
    /// simply joins that one.
    fn atomic<T>(&self, write: impl FnOnce() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        if !self.conn.is_autocommit() {
            return write();
        }
        let transaction = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let result = write()?;
        transaction.commit()?;
        Ok(result)
    }

    pub fn open() -> rusqlite::Result<Self> {
        Self::open_at(&data_file_path())
    }

    pub(crate) fn open_at(path: &Path) -> rusqlite::Result<Self> {
        let directory = path.parent().expect("data file has a parent dir");
        std::fs::create_dir_all(directory).map_err(sqlite_io_error)?;
        set_owner_only_permissions(directory, 0o700).map_err(sqlite_io_error)?;

        let connection = Connection::open(path)?;
        // Tightened before the first write, not after it: SQLite copies the
        // database file's mode onto the -wal and -shm it creates, and those hold
        // real event data. Chmodding after `from_connection` ran the migrations
        // left both of them at whatever the umask allowed.
        set_owner_only_permissions(path, 0o600).map_err(sqlite_io_error)?;
        Self::from_connection(connection)
    }

    /// The store opened for reading only: no migrations, no writes, and no
    /// database created if there isn't one already.
    ///
    /// This is what the `--agenda` command line uses. It runs on the bar
    /// widget's refresh timer — once a minute, against the same file a running
    /// Calix has open — so it must never be the thing that migrates the schema
    /// or takes a write lock behind the app's back.
    /// Whether there is a database on disk at all, as opposed to one that
    /// cannot be opened right now.
    pub fn database_exists() -> bool {
        data_file_path().exists()
    }

    pub fn open_read_only() -> rusqlite::Result<Self> {
        Self::open_read_only_at(&data_file_path())
    }

    pub(crate) fn open_read_only_at(path: &Path) -> rusqlite::Result<Self> {
        use rusqlite::OpenFlags;

        // No CREATE flag: a database that isn't there is an unset-up calendar,
        // and an empty one conjured here would answer "no meetings" forever.
        let read_only = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let connection = Connection::open_with_flags(path, read_only)?;
        // A read-only handle still shares the busy timeout: a concurrent
        // checkpoint by the running app shouldn't turn into an instant
        // `database is locked`.
        connection.busy_timeout(std::time::Duration::from_secs(5))?;

        // A read-only handle can create the -shm a WAL database needs, so long
        // as the directory allows it — that much needs no fallback. What it
        // cannot do is recover a -wal left behind by a crash, which SQLite
        // reports on the first read rather than at open; hence the probe. The
        // fallback handle can recover it, and still skips `from_connection`,
        // which is where the migrations we're keeping out of a once-a-minute
        // refresh live.
        if probe_readable(&connection).is_err() {
            let read_write = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let connection = Connection::open_with_flags(path, read_write)?;
            connection.busy_timeout(std::time::Duration::from_secs(5))?;
            return Ok(Self {
                conn: connection,
                sync_revision: Cell::new(0),
                sync_mark: Cell::new(None),
            });
        }
        Ok(Self {
            conn: connection,
            sync_revision: Cell::new(0),
            sync_mark: Cell::new(None),
        })
    }

    #[cfg(test)]
    pub(crate) fn open_in_memory() -> rusqlite::Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(conn: Connection) -> rusqlite::Result<Self> {
        // The UI thread and each background sync worker hold their own
        // connection; WAL plus a busy timeout lets them overlap instead of
        // failing immediately with `database is locked`.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS calendars (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                color TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS accounts (
                id INTEGER PRIMARY KEY,
                provider TEXT NOT NULL,
                provider_account_id TEXT NOT NULL,
                display_name TEXT NOT NULL,
                token_key TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY,
                calendar_id INTEGER NOT NULL REFERENCES calendars(id),
                title TEXT NOT NULL,
                start_at TEXT NOT NULL,
                end_at TEXT NOT NULL,
                all_day INTEGER NOT NULL DEFAULT 0,
                location TEXT,
                notes TEXT
            );
            CREATE TABLE IF NOT EXISTS app_settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS events_start_at ON events(start_at);
            ",
        )?;

        // SQLite has no `ADD COLUMN IF NOT EXISTS` — these two columns were
        // added after the tables above shipped, so existing databases need
        // an explicit existence check before altering.
        ensure_column(
            &conn,
            "calendars",
            "account_id",
            "INTEGER REFERENCES accounts(id)",
        )?;
        ensure_column(&conn, "calendars", "google_calendar_id", "TEXT")?;
        ensure_column(&conn, "calendars", "visible", "INTEGER NOT NULL DEFAULT 1")?;
        ensure_column(&conn, "events", "google_event_id", "TEXT")?;
        ensure_column(&conn, "events", "google_series_id", "TEXT")?;
        // The `icloud_*` columns hold CalDAV hrefs. iCloud was the first
        // CalDAV provider, so they kept its name; generic CalDAV accounts
        // (provider = 'caldav') store their calendar/event hrefs in the same
        // columns and are told apart by `accounts.provider`.
        ensure_column(&conn, "calendars", "icloud_calendar_id", "TEXT")?;
        ensure_column(&conn, "events", "icloud_event_id", "TEXT")?;
        // Stores an event's recurrence as its iCalendar RRULE value (e.g.
        // "FREQ=WEEKLY"); NULL for one-off events. See `crate::recurrence`.
        ensure_column(&conn, "events", "recurrence", "TEXT")?;
        // Desktop-alert lead time in minutes; NULL = no alert. Local-only:
        // the sync upserts never write it, so it survives re-syncs.
        ensure_column(&conn, "events", "reminder_minutes", "INTEGER")?;
        ensure_column(
            &conn,
            "events",
            "additional_reminders",
            "TEXT NOT NULL DEFAULT '[]'",
        )?;
        // Base URL for a generic CalDAV account's server; NULL for google and
        // icloud (iCloud uses a fixed well-known root).
        ensure_column(&conn, "accounts", "server_url", "TEXT")?;
        ensure_column(&conn, "accounts", "last_sync_at", "TEXT")?;
        ensure_column(&conn, "accounts", "last_sync_error", "TEXT")?;
        // JSON array of `Attendee`, written only by sync. `update_event` never
        // touches it, so editing an event locally keeps the provider's list.
        ensure_column(&conn, "events", "attendees", "TEXT")?;
        // A local series is one row with an RRULE. One occurrence can diverge
        // from it: `series_event_id` names the series, `original_start` names
        // the date it replaces, and `cancelled` drops that date entirely.
        ensure_column(&conn, "events", "series_event_id", "INTEGER")?;
        ensure_column(&conn, "events", "original_start", "TEXT")?;
        ensure_column(&conn, "events", "cancelled", "INTEGER NOT NULL DEFAULT 0")?;
        // Set by a local create/edit that has not yet been confirmed by a
        // successful remote write. Sync upserts and prunes skip these rows so
        // an in-flight drag cannot be overwritten by a concurrent pull.
        ensure_column(&conn, "events", "local_edit", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_column(&conn, "events", "local_write", "INTEGER NOT NULL DEFAULT 0")?;

        conn.execute_batch(
            "
            -- Account identity includes the server so the same username on
            -- two different CalDAV servers is two accounts, not one. google
            -- and icloud leave server_url NULL, and COALESCE('') keeps their
            -- identity effectively (provider, provider_account_id) as before.
            DROP INDEX IF EXISTS accounts_provider_remote_id;
            CREATE UNIQUE INDEX IF NOT EXISTS accounts_identity
                ON accounts(provider, provider_account_id, COALESCE(server_url, ''));
            CREATE UNIQUE INDEX IF NOT EXISTS accounts_token_key
                ON accounts(token_key);
            DROP INDEX IF EXISTS calendars_google_id;
            CREATE UNIQUE INDEX IF NOT EXISTS calendars_google_account_id
                ON calendars(account_id, google_calendar_id)
                WHERE account_id IS NOT NULL AND google_calendar_id IS NOT NULL;
            DROP INDEX IF EXISTS events_google_id;
            CREATE UNIQUE INDEX IF NOT EXISTS events_google_calendar_id
                ON events(calendar_id, google_event_id) WHERE google_event_id IS NOT NULL;
            CREATE UNIQUE INDEX IF NOT EXISTS calendars_icloud_account_id
                ON calendars(account_id, icloud_calendar_id)
                WHERE account_id IS NOT NULL AND icloud_calendar_id IS NOT NULL;
            CREATE UNIQUE INDEX IF NOT EXISTS events_icloud_calendar_id
                ON events(calendar_id, icloud_event_id) WHERE icloud_event_id IS NOT NULL;
            CREATE INDEX IF NOT EXISTS events_series_event_id
                ON events(series_event_id) WHERE series_event_id IS NOT NULL;
            CREATE UNIQUE INDEX IF NOT EXISTS events_series_occurrence
                ON events(series_event_id, original_start)
                WHERE series_event_id IS NOT NULL AND original_start IS NOT NULL;
            CREATE INDEX IF NOT EXISTS events_google_series_id
                ON events(calendar_id, google_series_id) WHERE google_series_id IS NOT NULL;
            ",
        )?;

        // Rows written before schema version 1 stored local-offset RFC3339
        // text; rewrite them once so TEXT comparisons are chronological.
        let schema_version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if schema_version < 1 {
            normalize_event_timestamps(&conn)?;
            conn.pragma_update(None, "user_version", 1)?;
        }

        let store = Store {
            conn,
            sync_revision: Cell::new(0),
            sync_mark: Cell::new(None),
        };
        store.ensure_default_calendar()?;
        Ok(store)
    }

    fn ensure_default_calendar(&self) -> rusqlite::Result<()> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM calendars", [], |row| row.get(0))?;
        if count == 0 {
            self.conn.execute(
                "INSERT INTO calendars (id, name, color) VALUES (1, 'Local', '#3584e4')",
                [],
            )?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn default_calendar_id(&self) -> i64 {
        1
    }

    pub fn setting(&self, key: &str) -> rusqlite::Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT value FROM app_settings WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        match rows.next()? {
            Some(row) => Ok(Some(row.get(0)?)),
            None => Ok(None),
        }
    }

    pub fn set_setting(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO app_settings (key, value)
             VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = ?2",
            params![key, value],
        )?;
        Ok(())
    }

    /// Whether a sidebar group is folded shut. Groups are open until folded,
    /// and stay as left through syncs, which rebuild the list, and restarts.
    pub fn sidebar_group_folded(&self, group: SidebarGroup) -> bool {
        self.folded_sidebar_groups().contains(&group.key())
    }

    pub fn set_sidebar_group_folded(
        &self,
        group: SidebarGroup,
        folded: bool,
    ) -> rusqlite::Result<()> {
        let mut keys = self.folded_sidebar_groups();
        keys.retain(|key| *key != group.key());
        if folded {
            keys.push(group.key());
        }
        self.set_setting(FOLDED_SIDEBAR_GROUPS_KEY, &keys.join(","))
    }

    fn folded_sidebar_groups(&self) -> Vec<String> {
        self.setting(FOLDED_SIDEBAR_GROUPS_KEY)
            .ok()
            .flatten()
            .map(|value| {
                value
                    .split(',')
                    .filter(|key| !key.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The last wall-clock instant an alert sweep completed, if one has.
    pub fn last_alert_check(&self) -> rusqlite::Result<Option<DateTime<Local>>> {
        let Some(value) = self.setting(crate::notify::CHECKPOINT_SETTING_KEY)? else {
            return Ok(None);
        };
        Ok(DateTime::parse_from_rfc3339(&value)
            .ok()
            .map(|timestamp| timestamp.with_timezone(&Local)))
    }

    pub fn set_last_alert_check(&self, when: DateTime<Local>) -> rusqlite::Result<()> {
        self.set_setting(
            crate::notify::CHECKPOINT_SETTING_KEY,
            &stored_timestamp(&when),
        )
    }

    pub fn local_calendars(&self) -> rusqlite::Result<Vec<Calendar>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, color, visible, google_calendar_id, icloud_calendar_id
             FROM calendars
             WHERE account_id IS NULL
             ORDER BY name",
        )?;
        let rows = stmt.query_map([], row_to_calendar)?;
        rows.collect()
    }

    pub fn calendars_for_account(&self, account_id: i64) -> rusqlite::Result<Vec<Calendar>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, color, visible, google_calendar_id, icloud_calendar_id
             FROM calendars
             WHERE account_id = ?1
             ORDER BY name",
        )?;
        let rows = stmt.query_map(params![account_id], row_to_calendar)?;
        rows.collect()
    }

    pub fn calendar_connections(&self) -> rusqlite::Result<Vec<CalendarConnection>> {
        let mut stmt = self.conn.prepare(
            "SELECT calendars.id, calendars.name, accounts.provider,
                    accounts.provider_account_id, accounts.token_key,
                    calendars.google_calendar_id, calendars.icloud_calendar_id,
                    calendars.visible, accounts.server_url
             FROM calendars
             LEFT JOIN accounts ON accounts.id = calendars.account_id
             ORDER BY accounts.provider IS NOT NULL, accounts.display_name, calendars.name",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(CalendarConnection {
                id: row.get(0)?,
                name: row.get(1)?,
                provider: row.get(2)?,
                provider_account_id: row.get(3)?,
                token_key: row.get(4)?,
                google_calendar_id: row.get(5)?,
                icloud_calendar_id: row.get(6)?,
                visible: row.get::<_, i64>(7)? != 0,
                server_url: row.get(8)?,
            })
        })?;
        rows.collect()
    }

    pub fn set_calendar_visible(&self, calendar_id: i64, visible: bool) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE calendars SET visible = ?1 WHERE id = ?2",
            params![visible as i64, calendar_id],
        )?;
        Ok(())
    }

    pub fn google_accounts(&self) -> rusqlite::Result<Vec<Account>> {
        self.accounts_for_provider("google")
    }

    pub fn icloud_accounts(&self) -> rusqlite::Result<Vec<Account>> {
        self.accounts_for_provider("icloud")
    }

    pub fn caldav_accounts(&self) -> rusqlite::Result<Vec<Account>> {
        self.accounts_for_provider("caldav")
    }

    pub fn accounts_for_provider(&self, provider: &str) -> rusqlite::Result<Vec<Account>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, provider, provider_account_id, display_name, token_key, server_url,
                    last_sync_at, last_sync_error
             FROM accounts
             WHERE provider = ?1
             ORDER BY display_name",
        )?;
        let rows = stmt.query_map(params![provider], row_to_account)?;
        rows.collect()
    }

    /// Every connected account across all providers, for the account-management
    /// UI. Ordered by provider then display name so the list is stable.
    pub fn all_accounts(&self) -> rusqlite::Result<Vec<Account>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, provider, provider_account_id, display_name, token_key, server_url,
                    last_sync_at, last_sync_error
             FROM accounts
             ORDER BY provider, display_name",
        )?;
        let rows = stmt.query_map([], row_to_account)?;
        rows.collect()
    }

    /// Forgets an account and everything cached under it: its events, then its
    /// calendars, then the row itself, in one transaction so a failure can't
    /// leave calendars orphaned from their account.
    ///
    /// Local only. Nothing is deleted on the provider, and the keyring entry is
    /// the caller's to remove — see the credential helpers.
    pub fn delete_account(&self, account_id: i64) -> rusqlite::Result<()> {
        self.conn.execute("BEGIN", [])?;
        let result = (|| -> rusqlite::Result<()> {
            self.conn.execute(
                "DELETE FROM events WHERE calendar_id IN
                     (SELECT id FROM calendars WHERE account_id = ?1)",
                params![account_id],
            )?;
            self.conn.execute(
                "DELETE FROM calendars WHERE account_id = ?1",
                params![account_id],
            )?;
            self.conn
                .execute("DELETE FROM accounts WHERE id = ?1", params![account_id])?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.conn.execute("COMMIT", [])?;
                Ok(())
            }
            Err(e) => {
                let _ = self.conn.execute("ROLLBACK", []);
                Err(e)
            }
        }
    }

    /// Records durable account health for the account center. A clean sync
    /// clears an older error; no credentials are included in the message.
    pub fn record_account_sync(
        &self,
        account_id: i64,
        error: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE accounts SET last_sync_at = ?1, last_sync_error = ?2 WHERE id = ?3",
            params![
                Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                error,
                account_id
            ],
        )?;
        Ok(())
    }

    /// Creates or updates a Google account row. `token_key` names the
    /// keyring entry holding the refresh token; the token itself stays out
    /// of SQLite.
    pub fn upsert_google_account(
        &self,
        provider_account_id: &str,
        display_name: &str,
        token_key: &str,
    ) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "INSERT INTO accounts (provider, provider_account_id, display_name, token_key)
             VALUES ('google', ?1, ?2, ?3)
             ON CONFLICT(provider, provider_account_id, COALESCE(server_url, ''))
             DO UPDATE SET display_name = ?2, token_key = ?3
             RETURNING id",
            params![provider_account_id, display_name, token_key],
            |row| row.get(0),
        )
    }

    pub fn upsert_icloud_account(
        &self,
        apple_id: &str,
        display_name: &str,
        token_key: &str,
    ) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "INSERT INTO accounts (provider, provider_account_id, display_name, token_key)
             VALUES ('icloud', ?1, ?2, ?3)
             ON CONFLICT(provider, provider_account_id, COALESCE(server_url, ''))
             DO UPDATE SET display_name = ?2, token_key = ?3
             RETURNING id",
            params![apple_id, display_name, token_key],
            |row| row.get(0),
        )
    }

    /// Creates or updates a generic CalDAV account, keyed on the
    /// `(username, server_url)` pair: reconnecting the same login to the same
    /// server updates that row, while the same username on a different server
    /// is a distinct account.
    pub fn upsert_caldav_account(
        &self,
        username: &str,
        server_url: &str,
        display_name: &str,
        token_key: &str,
    ) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "INSERT INTO accounts (provider, provider_account_id, display_name, token_key, server_url)
             VALUES ('caldav', ?1, ?2, ?3, ?4)
             ON CONFLICT(provider, provider_account_id, COALESCE(server_url, ''))
             DO UPDATE SET display_name = ?2, token_key = ?3, server_url = ?4
             RETURNING id",
            params![username, display_name, token_key, server_url],
            |row| row.get(0),
        )
    }

    /// Creates or updates a subscribed-calendar account. The link is both the
    /// identity and the address that gets fetched; there is no keyring secret.
    /// Subscribing to the same link again updates the display name in place.
    pub fn upsert_webcal_account(&self, url: &str, display_name: &str) -> rusqlite::Result<i64> {
        let token_key = format!("webcal:{url}");
        self.conn.query_row(
            "INSERT INTO accounts (provider, provider_account_id, display_name, token_key, server_url)
             VALUES ('webcal', ?1, ?2, ?3, ?1)
             ON CONFLICT(provider, provider_account_id, COALESCE(server_url, ''))
             DO UPDATE SET display_name = ?2, token_key = ?3, server_url = ?1
             RETURNING id",
            params![url, display_name, token_key],
            |row| row.get(0),
        )
    }

    /// Creates a Google-sourced calendar if `google_calendar_id` hasn't
    /// been seen before for `account_id`, or updates its name/color if it
    /// has. Returns the local calendar id either way.
    pub fn upsert_google_calendar(
        &self,
        account_id: i64,
        google_calendar_id: &str,
        name: &str,
        color: &str,
        visible: bool,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "UPDATE calendars
             SET account_id = ?1, name = ?3, color = ?4
             WHERE account_id IS NULL AND google_calendar_id = ?2",
            params![account_id, google_calendar_id, name, color],
        )?;

        self.upsert_synced_calendar(
            account_id,
            "google_calendar_id",
            google_calendar_id,
            name,
            color,
            visible,
        )
    }

    /// Upserts a CalDAV-sourced calendar, preserving the user's visibility choice.
    pub fn upsert_caldav_calendar(
        &self,
        account_id: i64,
        icloud_calendar_id: &str,
        name: &str,
        color: &str,
        visible: bool,
    ) -> rusqlite::Result<i64> {
        self.upsert_synced_calendar(
            account_id,
            "icloud_calendar_id",
            icloud_calendar_id,
            name,
            color,
            visible,
        )
    }

    fn upsert_synced_calendar(
        &self,
        account_id: i64,
        id_column: &str,
        remote_id: &str,
        name: &str,
        color: &str,
        visible: bool,
    ) -> rusqlite::Result<i64> {
        debug_assert!(id_column == "google_calendar_id" || id_column == "icloud_calendar_id");
        let sql = format!(
            "INSERT INTO calendars (account_id, name, color, {id_column}, visible)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id, {id_column})
             WHERE account_id IS NOT NULL AND {id_column} IS NOT NULL
             DO UPDATE SET name = ?2, color = ?3
             WHERE name IS NOT ?2 OR color IS NOT ?3
             RETURNING id"
        );
        let written = self
            .conn
            .prepare_cached(&sql)?
            .query_row(
                params![account_id, name, color, remote_id, visible as i64],
                |row| row.get(0),
            )
            .optional()?;
        match written {
            Some(id) => Ok(id),
            None => self
                .conn
                .prepare_cached(&format!(
                    "SELECT id FROM calendars WHERE account_id = ?1 AND {id_column} = ?2"
                ))?
                .query_row(params![account_id, remote_id], |row| row.get(0)),
        }
    }

    /// Events whose [start, end) span overlaps the given half-open range.
    /// Recurring events are expanded into their occurrences within the range.
    pub fn events_between(
        &self,
        range_start: DateTime<Local>,
        range_end: DateTime<Local>,
    ) -> rusqlite::Result<Vec<Event>> {
        // Non-recurring rows — including server-expanded synced instances, whose
        // recurrence column is NULL — filtered to the range.
        let mut stmt = self.conn.prepare(&format!(
            "{EVENT_SELECT}
             WHERE events.recurrence IS NULL
               AND events.cancelled = 0
               AND events.start_at < ?1 AND events.end_at > ?2
               AND calendars.visible != 0"
        ))?;
        let mut events: Vec<Event> = stmt
            .query_map(
                params![stored_timestamp(&range_end), stored_timestamp(&range_start)],
                row_to_event,
            )?
            .collect::<rusqlite::Result<Vec<Option<Event>>>>()?
            .into_iter()
            .flatten()
            .collect();

        // Recurring events have no server to expand them, and a master's own
        // stored span may fall outside the range, so fetch them all (unfiltered
        // by date) and expand client-side into the range. Dates that have an
        // exception row are left out; that row is already in `events` unless
        // the occurrence was cancelled.
        let replaced = self.replaced_occurrences()?;
        let mut recurring = self.conn.prepare(&format!(
            "{EVENT_SELECT} WHERE events.recurrence IS NOT NULL AND calendars.visible != 0"
        ))?;
        let masters = recurring
            .query_map([], row_to_event)?
            .collect::<rusqlite::Result<Vec<Option<Event>>>>()?;
        for master in masters.into_iter().flatten() {
            events.extend(expand_recurring(&master, range_start, range_end, &replaced));
        }

        events.sort_by_key(|event| event.start);
        Ok(events)
    }

    /// Events whose title, location, or notes contain `query`, oldest first.
    ///
    /// Scoped to visible calendars, matching [`Self::events_between`]: a
    /// calendar switched off in the sidebar is off everywhere, and search
    /// turning up events from a calendar you deliberately hid would be its own
    /// small betrayal.
    ///
    /// Recurring events match on their stored master, so a weekly series
    /// surfaces once rather than as one hit per occurrence — the series is what
    /// the user is looking for.
    pub fn search_events(&self, query: &str, limit: usize) -> rusqlite::Result<Vec<Event>> {
        let query = query.trim();
        // Answered before it reaches SQL: the pattern for an empty query is
        // `%%`, which matches every row in the database.
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let pattern = format!("%{}%", like_escape(query));
        // LIKE is case-insensitive for ASCII in SQLite, which is the behavior
        // wanted here; `location` and `notes` are nullable, and NULL LIKE
        // anything is NULL rather than false, so they need a default.
        let mut stmt = self.conn.prepare(&format!(
            "{EVENT_SELECT}
             WHERE calendars.visible != 0
               AND events.cancelled = 0
               AND (events.title LIKE ?1 ESCAPE '\\'
                    OR IFNULL(events.location, '') LIKE ?1 ESCAPE '\\'
                    OR IFNULL(events.notes, '') LIKE ?1 ESCAPE '\\')
             ORDER BY events.start_at
             LIMIT ?2"
        ))?;
        Ok(stmt
            .query_map(params![pattern, limit as i64], row_to_event)?
            .collect::<rusqlite::Result<Vec<Option<Event>>>>()?
            .into_iter()
            .flatten()
            .collect())
    }

    /// Locations this calendar has already used, most recently scheduled first
    /// — the offline half of the location field's type-ahead.
    ///
    /// `fragment` matches anywhere in the text, not just at the start: an
    /// address is rarely recalled from its house number. An empty fragment
    /// offers the most recent locations, which is what the picker shows before
    /// anything has been typed.
    ///
    /// Unlike [`Self::search_events`] this counts every calendar, hidden ones
    /// included. Suggesting text back to the person who typed it isn't the
    /// same as showing them an event from a calendar they switched off.
    pub fn recent_locations(&self, fragment: &str, limit: usize) -> rusqlite::Result<Vec<String>> {
        let pattern = format!("%{}%", like_escape(fragment.trim()));
        // Grouping case-insensitively while selecting the bare column leaves
        // SQLite to take `place` from the row that produced MAX(start_at), so
        // the most recent spelling of a place is the one offered back.
        let mut stmt = self.conn.prepare(
            "SELECT TRIM(events.location) AS place, MAX(events.start_at) AS last_used
             FROM events
             WHERE events.location IS NOT NULL
               AND TRIM(events.location) != ''
               AND TRIM(events.location) LIKE ?1 ESCAPE '\\'
             GROUP BY place COLLATE NOCASE
             ORDER BY last_used DESC
             LIMIT ?2",
        )?;
        stmt.query_map(params![pattern, limit as i64], |row| row.get(0))?
            .collect()
    }

    /// The stored event with `id`, if any. Unlike [`Self::events_between`] this
    /// returns the raw row — for a recurring event that's the series master, not
    /// an expanded occurrence.
    pub fn event_by_id(&self, id: i64) -> rusqlite::Result<Option<Event>> {
        self.conn
            .query_row(
                &format!("{EVENT_SELECT} WHERE events.id = ?1"),
                params![id],
                row_to_event,
            )
            .optional()
            .map(Option::flatten)
    }

    pub fn create_event(&self, calendar_id: i64, draft: &EventDraft) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO events (calendar_id, title, start_at, end_at, all_day, location, notes, recurrence, reminder_minutes, additional_reminders, series_event_id, original_start, cancelled)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                calendar_id,
                draft.title,
                stored_timestamp(&draft.start),
                stored_timestamp(&draft.end),
                draft.all_day as i64,
                draft.location,
                draft.notes,
                draft.recurrence.map(Frequency::to_rrule),
                draft.reminder_minutes,
                serde_json::to_string(&draft.additional_reminders).unwrap(),
                draft.instance_of,
                draft.original_start.as_ref().map(stored_timestamp),
                draft.cancelled as i64,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn update_event(&self, id: i64, draft: &EventDraft) -> rusqlite::Result<()> {
        self.atomic(|| self.update_event_rows(id, draft))
    }

    fn update_event_rows(&self, id: i64, draft: &EventDraft) -> rusqlite::Result<()> {
        let previous = self.event_by_id(id)?;
        self.conn.execute(
            "UPDATE events SET title = ?1, start_at = ?2, end_at = ?3, all_day = ?4,
             location = ?5, notes = ?6, recurrence = ?7, reminder_minutes = ?8,
             additional_reminders = ?10, series_event_id = ?11, original_start = ?12,
             cancelled = ?13
             WHERE id = ?9",
            params![
                draft.title,
                stored_timestamp(&draft.start),
                stored_timestamp(&draft.end),
                draft.all_day as i64,
                draft.location,
                draft.notes,
                draft.recurrence.map(Frequency::to_rrule),
                draft.reminder_minutes,
                id,
                serde_json::to_string(&draft.additional_reminders).unwrap(),
                draft.instance_of,
                draft.original_start.as_ref().map(stored_timestamp),
                draft.cancelled as i64,
            ],
        )?;
        self.stamp_local_write(id)?;
        // Moving a series has to take its exceptions with it, or a date that
        // was replaced no longer lines up with the occurrence it replaced.
        if let Some(previous) = previous
            && previous.recurrence.is_some()
            && draft.recurrence.is_some()
        {
            self.shift_overrides(&previous, draft)?;
        }
        Ok(())
    }

    /// Writes one occurrence of a local series without touching the others.
    ///
    /// The series keeps its rule. This date is stored as its own row, and the
    /// expanded copy of the series no longer appears on top of it. A second
    /// save of the same date updates that row.
    pub fn save_occurrence(
        &self,
        master_id: i64,
        original_start: DateTime<Local>,
        draft: &EventDraft,
    ) -> rusqlite::Result<OccurrenceSaved> {
        let Some(master) = self.event_by_id(master_id)? else {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        };
        let mut written = draft.clone();
        written.instance_of = Some(master_id);
        written.original_start = Some(original_start);
        written.recurrence = None;
        let existing = self.occurrence_id(master_id, original_start)?;
        if let Some(id) = existing {
            let previous = self.event_by_id(id)?.map(|event| event.draft());
            self.update_event(id, &written)?;
            Ok(OccurrenceSaved {
                id,
                previous,
                written,
            })
        } else {
            let id = self.create_event(master.calendar_id, &written)?;
            Ok(OccurrenceSaved {
                id,
                previous: None,
                written,
            })
        }
    }

    /// The exception rows of a local series, skipped dates included.
    ///
    /// Undo of deleting the series puts these back onto the new master id.
    /// The caller rewrites [`EventDraft::instance_of`] to that id.
    pub fn series_overrides(&self, master_id: i64) -> rusqlite::Result<Vec<EventDraft>> {
        let mut stmt = self
            .conn
            .prepare(&format!("{EVENT_SELECT} WHERE events.series_event_id = ?1"))?;
        Ok(stmt
            .query_map(params![master_id], row_to_event)?
            .collect::<rusqlite::Result<Vec<Option<Event>>>>()?
            .into_iter()
            .flatten()
            .map(|event| event.draft())
            .collect())
    }

    fn occurrence_id(
        &self,
        master_id: i64,
        original_start: DateTime<Local>,
    ) -> rusqlite::Result<Option<i64>> {
        self.conn
            .query_row(
                "SELECT id FROM events WHERE series_event_id = ?1 AND original_start = ?2",
                params![master_id, stored_timestamp(&original_start)],
                |row| row.get(0),
            )
            .optional()
    }

    /// Every series date that has an exception, including skipped ones.
    fn replaced_occurrences(&self) -> rusqlite::Result<HashSet<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT series_event_id, original_start FROM events
             WHERE series_event_id IS NOT NULL AND original_start IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    /// Slides every exception of `previous` by the same calendar-day and clock
    /// change that took the series to `draft`.
    fn shift_overrides(&self, previous: &Event, draft: &EventDraft) -> rusqlite::Result<()> {
        let day_delta =
            days_as_i32((draft.start.date_naive() - previous.start.date_naive()).num_days());
        let clock_delta = if previous.all_day || draft.all_day {
            Duration::zero()
        } else {
            Duration::seconds(
                i64::from(draft.start.time().num_seconds_from_midnight())
                    - i64::from(previous.start.time().num_seconds_from_midnight()),
            )
        };
        if day_delta == 0 && clock_delta.is_zero() {
            return Ok(());
        }
        let mut stmt = self
            .conn
            .prepare(&format!("{EVENT_SELECT} WHERE events.series_event_id = ?1"))?;
        let mut overrides = stmt
            .query_map(params![previous.id], row_to_event)?
            .collect::<rusqlite::Result<Vec<Option<Event>>>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        // No two exceptions of a series may claim the same occurrence, and the
        // rows move one at a time. Leading with the one furthest along in the
        // direction of travel means each lands on a slot already vacated.
        overrides.sort_by_key(|event| event.original_start);
        let later = day_delta > 0 || (day_delta == 0 && clock_delta > Duration::zero());
        if later {
            overrides.reverse();
        }
        for event in overrides {
            let mut override_draft = event.draft();
            override_draft.start = shift_wall(override_draft.start, day_delta, clock_delta);
            override_draft.end = shift_wall(override_draft.end, day_delta, clock_delta);
            if let Some(original) = override_draft.original_start {
                override_draft.original_start = Some(shift_wall(original, day_delta, clock_delta));
            }
            // An exception does not itself repeat, so this update does not
            // come back through here.
            self.update_event(event.id, &override_draft)?;
        }
        Ok(())
    }

    /// Marks `id` as holding an unpushed local change. Sync upserts and prunes
    /// skip the row until [`Self::clear_local_edit`].
    pub fn mark_local_edit(&self, id: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE events SET local_edit = 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// Clears the local-edit flag after a remote write succeeds, or after a
    /// failed remote write has been rolled back, so a later sync may apply
    /// server-side changes again.
    pub fn clear_local_edit(&self, id: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE events SET local_edit = 0 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    pub fn update_event_attendees(&self, id: i64, attendees: &[Attendee]) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE events SET attendees = ?1 WHERE id = ?2",
            params![attendees_to_json(attendees), id],
        )?;
        self.stamp_local_write(id)
    }

    pub fn delete_event(&self, id: i64) -> rusqlite::Result<()> {
        // Exceptions point at the series. Drop them with it, or deleting the
        // series would leave those dates behind as ordinary events.
        self.atomic(|| {
            self.conn
                .execute("DELETE FROM events WHERE series_event_id = ?1", params![id])?;
            self.conn
                .execute("DELETE FROM events WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    /// Creates or updates a Google-sourced event by its Google event id.
    ///
    /// `reminder_minutes` is written on INSERT but deliberately left out of the
    /// `DO UPDATE`: an alert is Calix-local — nothing sends it to Google, and
    /// nothing reads one back — so a later sync must leave the column alone
    /// rather than blank it. A newly expanded occurrence of a series copies
    /// the reminder from `inherit_reminder_from` (the series id) so an alert
    /// set at create time survives the first sync replacing the master row.
    ///
    /// Rows marked `local_edit` are not overwritten: an in-flight local change
    /// waiting on a remote push must not lose to a concurrent pull.
    pub fn upsert_google_event(
        &self,
        calendar_id: i64,
        google_event_id: &str,
        draft: &EventDraft,
        attendees: &[Attendee],
    ) -> rusqlite::Result<i64> {
        self.upsert_synced_event(
            calendar_id,
            "google_event_id",
            google_event_id,
            None,
            draft,
            attendees,
        )
    }

    /// [`Self::upsert_google_event`] for one expanded occurrence of a series,
    /// which takes its reminder from the series id rather than its own.
    pub fn upsert_google_event_from_series(
        &self,
        calendar_id: i64,
        google_event_id: &str,
        inherit_reminder_from: Option<&str>,
        draft: &EventDraft,
        attendees: &[Attendee],
    ) -> rusqlite::Result<i64> {
        self.upsert_synced_event(
            calendar_id,
            "google_event_id",
            google_event_id,
            inherit_reminder_from,
            draft,
            attendees,
        )
    }

    pub fn google_series_id(&self, id: i64) -> rusqlite::Result<Option<String>> {
        self.conn.query_row(
            "SELECT google_series_id FROM events WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
    }

    /// Creates or updates a CalDAV-sourced event by its href. Handles
    /// `reminder_minutes` and `local_edit` exactly as
    /// [`Self::upsert_google_event`] does. Expanded instances (`href#id`)
    /// inherit the reminder stored on the bare href.
    pub fn upsert_caldav_event(
        &self,
        calendar_id: i64,
        icloud_event_id: &str,
        draft: &EventDraft,
        attendees: &[Attendee],
    ) -> rusqlite::Result<i64> {
        self.upsert_synced_event(
            calendar_id,
            "icloud_event_id",
            icloud_event_id,
            icloud_event_id.split_once('#').map(|(href, _)| href),
            draft,
            attendees,
        )
    }

    /// A subscribed event, stored in the CalDAV id column because a feed is a
    /// list of iCalendar objects. Unlike a CalDAV upsert, this writes
    /// `recurrence`: a public feed is not expanded by a server, so a plain
    /// rule has to repeat locally. An excluded or moved date is a row linked
    /// to that series by `series_event_id` and `original_start`. Reminders
    /// are still left alone on update.
    pub fn upsert_subscription_event(
        &self,
        calendar_id: i64,
        event_id: &str,
        draft: &EventDraft,
    ) -> rusqlite::Result<i64> {
        let recurrence = draft.recurrence.map(Frequency::to_rrule);
        let additional = serde_json::to_string(&draft.additional_reminders).unwrap();
        let attendees = attendees_to_json(&draft.attendees);
        let original_start = draft.original_start.as_ref().map(stored_timestamp);
        let sql = "
            INSERT INTO events (
                calendar_id, title, start_at, end_at, all_day, location, notes,
                icloud_event_id, attendees, reminder_minutes, additional_reminders,
                recurrence, series_event_id, original_start, cancelled
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                COALESCE(
                    (SELECT reminder_minutes FROM events
                     WHERE calendar_id = ?1 AND icloud_event_id = ?8
                       AND reminder_minutes IS NOT NULL
                     LIMIT 1),
                    ?10
                ),
                COALESCE(
                    (SELECT additional_reminders FROM events
                     WHERE calendar_id = ?1 AND icloud_event_id = ?8
                     LIMIT 1),
                    ?11
                ),
                ?12, ?13, ?14, ?15)
            ON CONFLICT(calendar_id, icloud_event_id) WHERE icloud_event_id IS NOT NULL
            DO UPDATE SET
                title = ?2, start_at = ?3, end_at = ?4, all_day = ?5,
                location = ?6, notes = ?7, attendees = ?9, recurrence = ?12,
                series_event_id = ?13, original_start = ?14, cancelled = ?15
            WHERE local_edit = 0 AND (
                title IS NOT ?2 OR start_at IS NOT ?3 OR end_at IS NOT ?4
                OR all_day IS NOT ?5 OR location IS NOT ?6 OR notes IS NOT ?7
                OR attendees IS NOT ?9 OR recurrence IS NOT ?12
                OR series_event_id IS NOT ?13 OR original_start IS NOT ?14
                OR cancelled IS NOT ?15)
            RETURNING id";
        let written = self.conn.query_row(
            sql,
            params![
                calendar_id,
                draft.title,
                stored_timestamp(&draft.start),
                stored_timestamp(&draft.end),
                draft.all_day as i64,
                draft.location,
                draft.notes,
                event_id,
                attendees,
                draft.reminder_minutes,
                additional,
                recurrence,
                draft.instance_of,
                original_start,
                draft.cancelled as i64,
            ],
            |row| row.get(0),
        );
        match written {
            Err(rusqlite::Error::QueryReturnedNoRows) => self.conn.query_row(
                "SELECT id FROM events WHERE calendar_id = ?1 AND icloud_event_id = ?2",
                params![calendar_id, event_id],
                |row| row.get(0),
            ),
            other => other,
        }
    }

    /// The local id of a subscribed or CalDAV row, when that remote id is
    /// already stored on this calendar.
    pub(crate) fn id_for_icloud_event(
        &self,
        calendar_id: i64,
        remote_id: &str,
    ) -> rusqlite::Result<Option<i64>> {
        self.conn
            .query_row(
                "SELECT id FROM events WHERE calendar_id = ?1 AND icloud_event_id = ?2",
                params![calendar_id, remote_id],
                |row| row.get(0),
            )
            .optional()
    }

    /// Reports the row `remote_id` maps to, whether or not this call wrote it.
    ///
    /// `RETURNING` rather than `last_insert_rowid`, which says nothing useful
    /// when the upsert took the update branch. An unchanged or locally edited
    /// row skips that branch and returns no row, so look up its existing id:
    /// callers such as undo still need it even when nothing was written.
    fn upsert_synced_event(
        &self,
        calendar_id: i64,
        id_column: &str,
        remote_id: &str,
        inherit_reminder_from: Option<&str>,
        draft: &EventDraft,
        attendees: &[Attendee],
    ) -> rusqlite::Result<i64> {
        debug_assert!(
            id_column == "google_event_id" || id_column == "icloud_event_id",
            "id_column is a trusted SQL identifier"
        );
        let inherit = inherit_reminder_from.unwrap_or(remote_id);
        // Alerts are local and never come back from the provider, so a new
        // occurrence takes them from the series. The master row is pruned once
        // its start falls inside the sync window (expanded fetches never list
        // it), so a sibling occurrence stands in: Google ones by
        // `google_series_id`, CalDAV ones by their `href#` prefix. Both
        // columns come from the same row, master first.
        // Three lookups rather than one OR, so each can use an index; the
        // `#`..`$` range is the `href#` prefix ('$' sorts right after '#').
        let series_row = format!(
            "FROM events WHERE id = COALESCE(
                (SELECT id FROM events WHERE calendar_id = ?1 AND {id_column} = ?11),
                (SELECT id FROM events
                 WHERE calendar_id = ?1 AND google_series_id = ?11
                 ORDER BY start_at DESC LIMIT 1),
                (SELECT id FROM events
                 WHERE calendar_id = ?1
                   AND {id_column} > ?11 || '#' AND {id_column} < ?11 || '$'
                 ORDER BY start_at DESC LIMIT 1))"
        );
        let sql = format!(
            "INSERT INTO events (calendar_id, title, start_at, end_at, all_day, location, notes, {id_column}, attendees, reminder_minutes, google_series_id, additional_reminders)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                COALESCE((SELECT reminder_minutes {series_row}), ?10),
                ?12,
                COALESCE((SELECT additional_reminders {series_row}), ?13))
             ON CONFLICT(calendar_id, {id_column}) WHERE {id_column} IS NOT NULL
             DO UPDATE SET title = ?2, start_at = ?3, end_at = ?4, all_day = ?5, location = ?6, notes = ?7, attendees = ?9, google_series_id = ?12
             WHERE local_edit = 0 AND local_write <= ?14 AND (
                 title IS NOT ?2 OR start_at IS NOT ?3 OR end_at IS NOT ?4
                 OR all_day IS NOT ?5 OR location IS NOT ?6 OR notes IS NOT ?7
                 OR attendees IS NOT ?9 OR google_series_id IS NOT ?12)
             RETURNING id"
        );
        let written = self.conn.prepare_cached(&sql)?.query_row(
            params![
                calendar_id,
                draft.title,
                stored_timestamp(&draft.start),
                stored_timestamp(&draft.end),
                draft.all_day as i64,
                draft.location,
                draft.notes,
                remote_id,
                attendees_to_json(attendees),
                draft.reminder_minutes,
                inherit,
                if id_column == "google_event_id" {
                    inherit_reminder_from
                } else {
                    None
                },
                serde_json::to_string(&draft.additional_reminders).unwrap(),
                self.sync_mark(),
            ],
            |row| row.get(0),
        );
        match written {
            Err(rusqlite::Error::QueryReturnedNoRows) => self
                .conn
                .prepare_cached(&format!(
                    "SELECT id FROM events WHERE calendar_id = ?1 AND {id_column} = ?2"
                ))?
                .query_row(params![calendar_id, remote_id], |row| row.get(0)),
            other => other,
        }
    }

    /// Removes previously-synced events for `calendar_id` that are no
    /// longer in `keep_google_ids` — i.e. deleted on Google's side since
    /// the last sync.
    pub fn prune_google_events(
        &self,
        calendar_id: i64,
        keep_google_ids: &[String],
        range_start: DateTime<Local>,
        range_end: DateTime<Local>,
    ) -> rusqlite::Result<()> {
        if keep_google_ids.is_empty() {
            self.conn.execute(
                "DELETE FROM events
                 WHERE calendar_id = ?1 AND google_event_id IS NOT NULL
                   AND start_at < ?2 AND end_at > ?3
                   AND local_edit = 0 AND local_write <= ?4",
                params![
                    calendar_id,
                    stored_timestamp(&range_end),
                    stored_timestamp(&range_start),
                    self.sync_mark(),
                ],
            )?;
            return Ok(());
        }

        let placeholders = placeholders(keep_google_ids.len());
        let sql = format!(
            "DELETE FROM events
             WHERE calendar_id = ? AND google_event_id IS NOT NULL
               AND start_at < ? AND end_at > ?
               AND local_edit = 0 AND local_write <= ?
               AND google_event_id NOT IN ({placeholders})"
        );
        let range_end = stored_timestamp(&range_end);
        let range_start = stored_timestamp(&range_start);
        let mark = self.sync_mark();
        let mut params: Vec<&dyn rusqlite::ToSql> =
            vec![&calendar_id, &range_end, &range_start, &mark];
        params.extend(keep_google_ids.iter().map(|id| id as &dyn rusqlite::ToSql));
        self.conn.execute(&sql, params.as_slice())?;
        Ok(())
    }

    /// Deletes cached CalDAV events in the sync window that the server no
    /// longer lists.
    ///
    /// `keep_icloud_ids` are the ids read back in full. `keep_resource_hrefs`
    /// are resources the sync couldn't read completely: every cached event
    /// under one of those survives, whatever its `href#instance` id, because
    /// the sync can't name the instance that went missing.
    pub fn prune_caldav_events(
        &self,
        calendar_id: i64,
        keep_icloud_ids: &[String],
        keep_resource_hrefs: &[String],
        range_start: DateTime<Local>,
        range_end: DateTime<Local>,
    ) -> rusqlite::Result<()> {
        let mut sql = String::from(
            "DELETE FROM events
             WHERE calendar_id = ? AND icloud_event_id IS NOT NULL
               AND start_at < ? AND end_at > ?
               AND local_edit = 0 AND local_write <= ?",
        );
        let range_end = stored_timestamp(&range_end);
        let range_start = stored_timestamp(&range_start);
        let mark = self.sync_mark();
        let mut params: Vec<&dyn rusqlite::ToSql> =
            vec![&calendar_id, &range_end, &range_start, &mark];

        if !keep_icloud_ids.is_empty() {
            sql.push_str(&format!(
                " AND icloud_event_id NOT IN ({})",
                placeholders(keep_icloud_ids.len())
            ));
            params.extend(keep_icloud_ids.iter().map(|id| id as &dyn rusqlite::ToSql));
        }
        if !keep_resource_hrefs.is_empty() {
            // The resource href is the id up to its first '#'; appending one
            // makes instr() find a separator even for a plain, un-suffixed id.
            sql.push_str(&format!(
                " AND substr(icloud_event_id, 1, instr(icloud_event_id || '#', '#') - 1) \
                  NOT IN ({})",
                placeholders(keep_resource_hrefs.len())
            ));
            params.extend(
                keep_resource_hrefs
                    .iter()
                    .map(|href| href as &dyn rusqlite::ToSql),
            );
        }

        self.conn.execute(&sql, params.as_slice())?;
        Ok(())
    }

    /// Drops subscribed events this feed no longer contains.
    ///
    /// Unlike a CalDAV prune, this is not limited to the sync window. A plain
    /// repeating event is one row whose start may be years outside that
    /// window, and a feed that drops it has to drop the row too. Rows with no
    /// remote id are leftovers (a local exception on a read-only calendar)
    /// and go with them.
    pub fn prune_subscription_events(
        &self,
        calendar_id: i64,
        keep_ids: &[String],
    ) -> rusqlite::Result<()> {
        if keep_ids.is_empty() {
            self.conn.execute(
                "DELETE FROM events WHERE calendar_id = ?1 AND local_edit = 0",
                params![calendar_id],
            )?;
            return Ok(());
        }
        let sql = format!(
            "DELETE FROM events
             WHERE calendar_id = ?1 AND local_edit = 0
               AND (icloud_event_id IS NULL OR icloud_event_id NOT IN ({}))",
            placeholders(keep_ids.len())
        );
        let mut params: Vec<&dyn rusqlite::ToSql> = vec![&calendar_id];
        params.extend(keep_ids.iter().map(|id| id as &dyn rusqlite::ToSql));
        self.conn.execute(&sql, params.as_slice())?;
        Ok(())
    }

    pub fn prune_caldav_calendars(
        &self,
        account_id: i64,
        keep_icloud_ids: &[String],
    ) -> rusqlite::Result<()> {
        if keep_icloud_ids.is_empty() {
            self.conn.execute(
                "DELETE FROM events
                 WHERE calendar_id IN (
                     SELECT id FROM calendars
                     WHERE account_id = ?1 AND icloud_calendar_id IS NOT NULL
                 )",
                params![account_id],
            )?;
            self.conn.execute(
                "DELETE FROM calendars
                 WHERE account_id = ?1 AND icloud_calendar_id IS NOT NULL",
                params![account_id],
            )?;
            return Ok(());
        }

        let placeholders = placeholders(keep_icloud_ids.len());
        let event_sql = format!(
            "DELETE FROM events
             WHERE calendar_id IN (
                 SELECT id FROM calendars
                 WHERE account_id = ? AND icloud_calendar_id IS NOT NULL
                   AND icloud_calendar_id NOT IN ({placeholders})
             )"
        );
        let mut event_params: Vec<&dyn rusqlite::ToSql> = vec![&account_id];
        event_params.extend(keep_icloud_ids.iter().map(|id| id as &dyn rusqlite::ToSql));
        self.conn.execute(&event_sql, event_params.as_slice())?;

        let calendar_sql = format!(
            "DELETE FROM calendars
             WHERE account_id = ? AND icloud_calendar_id IS NOT NULL
               AND icloud_calendar_id NOT IN ({placeholders})"
        );
        let mut calendar_params: Vec<&dyn rusqlite::ToSql> = vec![&account_id];
        calendar_params.extend(keep_icloud_ids.iter().map(|id| id as &dyn rusqlite::ToSql));
        self.conn
            .execute(&calendar_sql, calendar_params.as_slice())?;
        Ok(())
    }

    pub fn prune_google_calendars(
        &self,
        account_id: i64,
        keep_google_ids: &[String],
    ) -> rusqlite::Result<()> {
        if keep_google_ids.is_empty() {
            self.conn.execute(
                "DELETE FROM events
                 WHERE calendar_id IN (
                     SELECT id FROM calendars
                     WHERE account_id = ?1 AND google_calendar_id IS NOT NULL
                 )",
                params![account_id],
            )?;
            self.conn.execute(
                "DELETE FROM calendars
                 WHERE account_id = ?1 AND google_calendar_id IS NOT NULL",
                params![account_id],
            )?;
            return Ok(());
        }

        let placeholders = placeholders(keep_google_ids.len());
        let event_sql = format!(
            "DELETE FROM events
             WHERE calendar_id IN (
                 SELECT id FROM calendars
                 WHERE account_id = ? AND google_calendar_id IS NOT NULL
                   AND google_calendar_id NOT IN ({placeholders})
             )"
        );
        let mut event_params: Vec<&dyn rusqlite::ToSql> = vec![&account_id];
        event_params.extend(keep_google_ids.iter().map(|id| id as &dyn rusqlite::ToSql));
        self.conn.execute(&event_sql, event_params.as_slice())?;

        let calendar_sql = format!(
            "DELETE FROM calendars
             WHERE account_id = ? AND google_calendar_id IS NOT NULL
               AND google_calendar_id NOT IN ({placeholders})"
        );
        let mut calendar_params: Vec<&dyn rusqlite::ToSql> = vec![&account_id];
        calendar_params.extend(keep_google_ids.iter().map(|id| id as &dyn rusqlite::ToSql));
        self.conn
            .execute(&calendar_sql, calendar_params.as_slice())?;
        Ok(())
    }

    #[cfg(test)]
    fn calendar_row(&self, id: i64) -> rusqlite::Result<(String, String)> {
        self.conn.query_row(
            "SELECT name, color FROM calendars WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    }
}

fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    ddl_type: &str,
) -> rusqlite::Result<()> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, column],
        |row| row.get(0),
    )?;
    if exists == 0 {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {ddl_type}"),
            [],
        )?;
    }
    Ok(())
}

/// The columns [`row_to_event`] reads, with the joins supplying the calendar
/// and account fields. Callers append their own `WHERE` (and any `ORDER BY`).
/// Escapes the characters SQL `LIKE` treats as wildcards, so a literal `%` or
/// `_` typed into the search box matches itself.
///
/// Without this, searching for `%` matches every event in the database and
/// `_` matches any single character — the two most likely ways for a search to
/// look broken while behaving exactly as written. The backslash must be escaped
/// first, or it would escape the escapes added after it.
fn like_escape(query: &str) -> String {
    query
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

const EVENT_SELECT: &str = "SELECT events.id, events.calendar_id, calendars.name, calendars.color,
            accounts.provider, accounts.provider_account_id, accounts.token_key,
            calendars.google_calendar_id,
            events.title, events.start_at,
            events.end_at, events.all_day, events.location, events.notes,
            events.google_event_id, events.icloud_event_id,
            accounts.server_url, events.recurrence, events.reminder_minutes,
            events.attendees, events.additional_reminders,
            events.series_event_id, events.original_start, events.cancelled
     FROM events
     JOIN calendars ON calendars.id = events.calendar_id
     LEFT JOIN accounts ON accounts.id = calendars.account_id";

/// The occurrences of a recurring `master` overlapping the range. Each is a
/// clone carrying the master's id and recurrence, plus which date it is, so
/// one of them can be edited without the others. Dates in `replaced` already
/// have an exception row and are left out.
fn expand_recurring(
    master: &Event,
    range_start: DateTime<Local>,
    range_end: DateTime<Local>,
    replaced: &HashSet<(i64, String)>,
) -> Vec<Event> {
    let Some(freq) = master.recurrence else {
        return Vec::new();
    };
    let span_days = (master.end.date_naive() - master.start.date_naive())
        .num_days()
        .max(1);
    let duration = if master.all_day {
        chrono::Duration::days(span_days)
    } else {
        master.end - master.start
    };
    let end_at = |start: &DateTime<Local>| {
        if master.all_day {
            day_start(start.date_naive() + chrono::Duration::days(span_days))
        } else {
            *start + duration
        }
    };
    crate::recurrence::occurrences_with_end_in(
        master.start,
        duration,
        freq,
        range_start,
        range_end,
        end_at,
    )
    .into_iter()
    .filter(|start| !replaced.contains(&(master.id, stored_timestamp(start))))
    .map(|start| {
        let mut occurrence = master.clone();
        occurrence.end = end_at(&start);
        occurrence.start = start;
        occurrence.instance_of = Some(master.id);
        occurrence.original_start = Some(start);
        occurrence.cancelled = false;
        occurrence
    })
    .collect()
}

fn days_as_i32(days: i64) -> i32 {
    i32::try_from(days).unwrap_or(if days.is_negative() {
        i32::MIN
    } else {
        i32::MAX
    })
}

/// The master row after one occurrence was edited.
///
/// The stored row is the first occurrence, not the block that was dragged.
/// The series keeps its shape: the same calendar-day distance and the same
/// clock change, measured from the grabbed occurrence to where it landed.
/// The day is applied first and the clock second, so a 23:00 dragged to 01:00
/// the next morning is one day forward and 22 hours back — 01:00, not a
/// second day earlier from also counting the midnight wrap.
#[cfg(any(test, feature = "gui"))]
pub(crate) fn shift_series(master: &Event, occurrence: &Event, edited: &EventDraft) -> EventDraft {
    let day_delta =
        days_as_i32((edited.start.date_naive() - occurrence.start.date_naive()).num_days());
    if edited.all_day {
        let span_days = days_as_i32(
            (edited.end.date_naive() - edited.start.date_naive())
                .num_days()
                .max(1),
        );
        let start_date = crate::date_util::shift_days(master.start.date_naive(), day_delta);
        return EventDraft {
            start: day_start(start_date),
            end: day_start(crate::date_util::shift_days(start_date, span_days)),
            all_day: true,
            ..master.draft()
        };
    }

    let clock_delta = Duration::seconds(
        i64::from(edited.start.time().num_seconds_from_midnight())
            - i64::from(occurrence.start.time().num_seconds_from_midnight()),
    );
    let start_date = crate::date_util::shift_days(master.start.date_naive(), day_delta);
    let start = crate::date_util::resolve_forward(&Local, start_date.and_time(master.start.time()))
        + clock_delta;
    let duration = edited.end - edited.start;
    EventDraft {
        start,
        end: start + duration,
        all_day: false,
        ..master.draft()
    }
}

/// The series after an "All events" edit of one occurrence.
///
/// Times move with [`shift_series`]. The title, place, notes, repeat rule and
/// reminders come from the form. A stored exception keeps the title it already
/// has; this only describes the master.
#[cfg(any(test, feature = "gui"))]
pub(crate) fn series_edit(master: &Event, occurrence: &Event, form: &EventDraft) -> EventDraft {
    let mut shifted = shift_series(master, occurrence, form);
    shifted.title = form.title.clone();
    shifted.location = form.location.clone();
    shifted.notes = form.notes.clone();
    shifted.recurrence = form.recurrence;
    shifted.reminder_minutes = form.reminder_minutes;
    shifted.additional_reminders = form.additional_reminders.clone();
    shifted
}

/// Moves `instant` by a number of calendar days and a clock change. The day
/// is applied first so a DST boundary cannot turn a one-day move into 23 or
/// 25 hours.
fn shift_wall(instant: DateTime<Local>, day_delta: i32, clock_delta: Duration) -> DateTime<Local> {
    let seconds = i64::from(instant.time().num_seconds_from_midnight()) + clock_delta.num_seconds();
    let extra_days = i32::try_from(seconds.div_euclid(86_400)).unwrap_or(0);
    let wrapped = u32::try_from(seconds.rem_euclid(86_400)).unwrap_or(0);
    let date =
        crate::date_util::shift_days(instant.date_naive(), day_delta.saturating_add(extra_days));
    let time = NaiveTime::from_num_seconds_from_midnight_opt(wrapped, 0).unwrap_or(NaiveTime::MIN);
    crate::date_util::resolve_forward(&Local, date.and_time(time))
}

/// `None` for a row whose stored timestamps can't be read — see
/// [`parse_rfc3339`]. Callers drop those rows instead of failing the query, so
/// one damaged row costs a single event rather than the whole calendar.
fn row_to_event(row: &rusqlite::Row) -> rusqlite::Result<Option<Event>> {
    let start_at: String = row.get(9)?;
    let end_at: String = row.get(10)?;
    let (Some(start), Some(end)) = (parse_rfc3339(&start_at), parse_rfc3339(&end_at)) else {
        return Ok(None);
    };
    Ok(Some(Event {
        id: row.get(0)?,
        calendar_id: row.get(1)?,
        calendar_name: row.get(2)?,
        calendar_color: row.get(3)?,
        account_provider: row.get(4)?,
        account_provider_id: row.get(5)?,
        account_token_key: row.get(6)?,
        google_calendar_id: row.get(7)?,
        title: row.get(8)?,
        start,
        end,
        all_day: row.get::<_, i64>(11)? != 0,
        location: row.get(12)?,
        notes: row.get(13)?,
        google_event_id: row.get(14)?,
        icloud_event_id: row.get(15)?,
        account_server_url: row.get(16)?,
        recurrence: row
            .get::<_, Option<String>>(17)?
            .as_deref()
            .and_then(Frequency::from_rrule),
        reminder_minutes: row.get(18)?,
        additional_reminders: serde_json::from_str(&row.get::<_, String>(20)?).unwrap_or_default(),
        attendees: attendees_from_json(row.get(19)?),
        instance_of: row.get(21)?,
        original_start: row
            .get::<_, Option<String>>(22)?
            .as_deref()
            .and_then(parse_rfc3339),
        cancelled: row.get::<_, i64>(23)? != 0,
    }))
}

/// Serializes an attendee list for storage. An empty list is stored as SQL NULL
/// rather than `"[]"`, so purely local events keep a NULL column.
fn attendees_to_json(attendees: &[Attendee]) -> Option<String> {
    (!attendees.is_empty()).then(|| {
        serde_json::to_string(attendees)
            .expect("attendee lists are plain strings and always encode")
    })
}

/// Parses a stored attendee list. Anything unreadable degrades to an empty
/// list — a malformed column shouldn't stop the event itself from loading.
fn attendees_from_json(raw: Option<String>) -> Vec<Attendee> {
    raw.and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

fn row_to_account(row: &rusqlite::Row) -> rusqlite::Result<Account> {
    Ok(Account {
        id: row.get(0)?,
        provider: row.get(1)?,
        provider_account_id: row.get(2)?,
        display_name: row.get(3)?,
        token_key: row.get(4)?,
        server_url: row.get(5)?,
        last_sync_at: row.get(6)?,
        last_sync_error: row.get(7)?,
    })
}

fn row_to_calendar(row: &rusqlite::Row) -> rusqlite::Result<Calendar> {
    Ok(Calendar {
        id: row.get(0)?,
        name: row.get(1)?,
        color: row.get(2)?,
        visible: row.get::<_, i64>(3)? != 0,
        google_calendar_id: row.get(4)?,
        icloud_calendar_id: row.get(5)?,
    })
}

/// Parses a stored timestamp, or `None` for a value this app could not have
/// written — a hand-edited row, a half-applied migration, a partial restore.
///
/// Reported and skipped rather than trusted: the alternatives are inventing a
/// date for the row or panicking, and a panic here takes the whole app down
/// while events are being loaded, which is every time the grid is drawn.
fn parse_rfc3339(s: &str) -> Option<DateTime<Local>> {
    match DateTime::parse_from_rfc3339(s) {
        Ok(parsed) => Some(parsed.with_timezone(&Local)),
        Err(error) => {
            eprintln!("calix: ignoring an event with an unreadable timestamp {s:?}: {error}");
            None
        }
    }
}

/// A comma-separated run of `n` SQL parameter placeholders, for the `IN (…)`
/// clauses whose length is only known at runtime.
fn placeholders(n: usize) -> String {
    std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",")
}

/// Serializes an instant for storage: UTC, whole seconds, `Z` suffix. The
/// SQL above compares `start_at`/`end_at` as TEXT (range queries, pruning,
/// ORDER BY), which is only chronological if every stored value shares one
/// offset and precision — local-offset RFC3339 text does not sort by instant.
fn stored_timestamp(instant: &DateTime<Local>) -> String {
    instant
        .with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Rewrites rows stored by earlier versions as local-offset RFC3339 text
/// (`2026-11-01T01:30:00-04:00`) into the form `stored_timestamp` writes, so
/// TEXT comparisons stay chronological across the whole table.
fn normalize_event_timestamps(conn: &Connection) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare("SELECT id, start_at, end_at FROM events")?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, start, end) in rows {
        let normalized_start = normalized_timestamp(&start);
        let normalized_end = normalized_timestamp(&end);
        if normalized_start.is_some() || normalized_end.is_some() {
            conn.execute(
                "UPDATE events SET start_at = ?1, end_at = ?2 WHERE id = ?3",
                params![
                    normalized_start.unwrap_or(start),
                    normalized_end.unwrap_or(end),
                    id
                ],
            )?;
        }
    }
    Ok(())
}

/// `Some(normalized)` when `value` parses and isn't already in stored form;
/// `None` leaves unparseable or already-normalized text untouched.
fn normalized_timestamp(value: &str) -> Option<String> {
    let normalized = DateTime::parse_from_rfc3339(value)
        .ok()?
        .with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    (normalized != value).then_some(normalized)
}

/// One real read, to find out whether this connection can actually see the
/// database's contents — see [`Store::open_read_only_at`].
fn probe_readable(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
}

fn data_file_path() -> PathBuf {
    crate::xdg::data_home().join("calix").join("calix.sqlite3")
}

fn sqlite_io_error(error: std::io::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(error))
}

#[cfg(unix)]
fn set_owner_only_permissions(path: &std::path::Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let permissions = std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(path, permissions)
}

#[cfg(not(unix))]
fn set_owner_only_permissions(_path: &std::path::Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recurrence::Frequency;
    use chrono::{Duration, TimeZone};

    fn draft(title: &str, start: DateTime<Local>, end: DateTime<Local>) -> EventDraft {
        EventDraft {
            title: title.to_string(),
            start,
            end,
            all_day: false,
            location: None,
            notes: None,
            recurrence: None,
            reminder_minutes: None,
            additional_reminders: Vec::new(),
            attendees: Vec::new(),
            instance_of: None,
            original_start: None,
            cancelled: false,
        }
    }

    #[test]
    fn multiple_reminders_survive_storage_edits_and_sync() {
        let store = store_with(&[("Original", None, None)]);
        let mut draft = store.event_by_id(1).unwrap().unwrap().draft();
        draft.reminder_minutes = Some(10);
        draft.additional_reminders = vec![60, 1440];
        let id = store.create_event(1, &draft).unwrap();
        assert_eq!(
            store.event_by_id(id).unwrap().unwrap().additional_reminders,
            vec![60, 1440]
        );
        draft.additional_reminders = vec![30];
        store.update_event(id, &draft).unwrap();
        assert_eq!(
            store.event_by_id(id).unwrap().unwrap().additional_reminders,
            vec![30]
        );
        let remote = store.upsert_google_event(1, "remote", &draft, &[]).unwrap();
        draft.additional_reminders.clear();
        store.upsert_google_event(1, "remote", &draft, &[]).unwrap();
        assert_eq!(
            store
                .event_by_id(remote)
                .unwrap()
                .unwrap()
                .additional_reminders,
            vec![30]
        );
    }

    #[test]
    fn syncing_a_google_occurrence_retains_its_series_identity() {
        let store = store_with(&[("Original", None, None)]);
        let draft = store.event_by_id(1).unwrap().unwrap().draft();
        let id = store
            .upsert_google_event_from_series(1, "instance", Some("master"), &draft, &[])
            .unwrap();
        assert_eq!(
            store.google_series_id(id).unwrap().as_deref(),
            Some("master")
        );
        store
            .upsert_google_event_from_series(1, "instance", None, &draft, &[])
            .unwrap();
        assert_eq!(store.google_series_id(id).unwrap(), None);
    }

    #[test]
    fn a_failed_sync_batch_rolls_back_upserts_and_pruning() {
        let store = store_with(&[("Original", None, None)]);
        let original = store.event_by_id(1).unwrap().unwrap();
        let before = store.sync_revision();
        let result: rusqlite::Result<()> = store.sync_batch(|| {
            store.delete_event(original.id)?;
            store.upsert_google_event(1, "new", &original.draft(), &[])?;
            Err(rusqlite::Error::InvalidQuery)
        });
        assert!(result.is_err());
        assert!(
            store.event_by_id(original.id).unwrap().is_some(),
            "pruning must roll back"
        );
        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT count(*) FROM events WHERE google_event_id IS NOT NULL",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
        assert_eq!(store.sync_revision(), before);
        assert!(store.conn.is_autocommit());
    }

    #[test]
    fn a_sync_batch_advances_its_revision_only_for_committed_changes() {
        let store = store_with(&[("Original", None, None)]);
        let event = store.event_by_id(1).unwrap().unwrap().draft();
        let before = store.sync_revision();
        let id = store
            .sync_batch(|| store.upsert_google_event(1, "remote", &event, &[]))
            .unwrap();
        assert_ne!(store.sync_revision(), before);
        let committed = store.sync_revision();
        assert_eq!(
            store
                .sync_batch(|| store.upsert_google_event(1, "remote", &event, &[]))
                .unwrap(),
            id
        );
        assert_eq!(
            store.sync_revision(),
            committed,
            "an unchanged batch is not news"
        );
        let _: rusqlite::Result<()> = store.sync_batch(|| {
            store.delete_event(id)?;
            Err(rusqlite::Error::InvalidQuery)
        });
        store.sync_batch(|| Ok(())).unwrap();
        assert_eq!(
            store.sync_revision(),
            committed,
            "rolled-back writes cannot leak into the next batch"
        );
        assert!(store.event_by_id(id).unwrap().is_some());
    }

    #[test]
    fn a_panicking_sync_batch_releases_its_transaction_without_committing() {
        let store = store_with(&[("Original", None, None)]);
        let before = store.sync_revision();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: rusqlite::Result<()> = store.sync_batch(|| {
                store.delete_event(1)?;
                panic!("interrupted batch");
            });
        }));
        assert!(panic.is_err());
        assert!(store.conn.is_autocommit());
        assert!(store.event_by_id(1).unwrap().is_some());
        assert_eq!(store.sync_revision(), before);
    }

    #[test]
    fn identical_synced_events_do_not_write_again_and_keep_their_ids() {
        let store = Store::open_in_memory().unwrap();
        let start = day_start(NaiveDate::from_ymd_opt(2026, 10, 10).unwrap());
        let event = draft("Meeting", start, start + Duration::hours(1));
        for column in ["google_event_id", "icloud_event_id"] {
            let id = store
                .upsert_synced_event(1, column, "remote", None, &event, &[])
                .unwrap();
            let before = store.conn.total_changes();
            assert_eq!(
                store
                    .upsert_synced_event(1, column, "remote", None, &event, &[])
                    .unwrap(),
                id
            );
            assert_eq!(
                store.conn.total_changes(),
                before,
                "unchanged {column} event wrote again"
            );
        }
    }

    #[test]
    fn each_changed_remote_field_is_written_including_cleared_optional_fields() {
        let store = Store::open_in_memory().unwrap();
        let start = day_start(NaiveDate::from_ymd_opt(2026, 10, 10).unwrap());
        let original = draft("Meeting", start, start + Duration::hours(1));
        let mut versions = Vec::new();
        let mut event = original.clone();
        event.title = "Renamed".into();
        versions.push(event.clone());
        event.start += Duration::minutes(5);
        versions.push(event.clone());
        event.end += Duration::minutes(10);
        versions.push(event.clone());
        event.all_day = true;
        versions.push(event.clone());
        event.location = Some("Room".into());
        versions.push(event.clone());
        event.notes = Some("Notes".into());
        versions.push(event.clone());
        event.attendees.push(Attendee {
            email: "test@example.com".into(),
            name: None,
            status: Some("accepted".into()),
            is_self: true,
        });
        versions.push(event.clone());
        event.location = None;
        versions.push(event.clone());
        event.notes = None;
        versions.push(event.clone());
        event.attendees.clear();
        versions.push(event);
        for column in ["google_event_id", "icloud_event_id"] {
            let id = store
                .upsert_synced_event(1, column, "remote", None, &original, &[])
                .unwrap();
            for version in &versions {
                let before = store.conn.total_changes();
                assert_eq!(
                    store
                        .upsert_synced_event(1, column, "remote", None, version, &version.attendees)
                        .unwrap(),
                    id
                );
                assert!(store.conn.total_changes() > before);
                assert_eq!(store.event_by_id(id).unwrap().unwrap().draft(), *version);
            }
        }
    }

    /// A local storage benchmark, not an end-to-end sync timing. Run with
    /// `cargo test benchmark_sync_batches -- --ignored --nocapture`.
    #[test]
    #[ignore = "manual storage benchmark using temporary SQLite files"]
    fn benchmark_sync_batches() {
        let start = day_start(NaiveDate::from_ymd_opt(2026, 10, 10).unwrap());
        let event = draft("Meeting", start, start + Duration::hours(1));
        let ids: Vec<_> = (0..1000).map(|i| format!("event-{i}")).collect();
        for batched in [false, true] {
            let path = temp_db_path(if batched {
                "batch-benchmark"
            } else {
                "autocommit-benchmark"
            });
            remove_db(&path);
            let store = Store::open_at(&path).unwrap();
            let write = || -> rusqlite::Result<()> {
                for id in &ids {
                    store.upsert_google_event(1, id, &event, &[])?;
                }
                store.prune_google_events(1, &ids, start, start + Duration::days(1))
            };
            let timer = std::time::Instant::now();
            if batched {
                store.sync_batch(write).unwrap();
            } else {
                write().unwrap();
            }
            let initial = timer.elapsed();
            let before = store.conn.total_changes();
            let timer = std::time::Instant::now();
            store.sync_batch(write).unwrap();
            let unchanged = timer.elapsed();
            assert_eq!(store.conn.total_changes(), before);
            eprintln!(
                "1000 events, batched={batched}: initial={initial:?}, unchanged={unchanged:?}, unchanged writes=0"
            );
            drop(store);
            remove_db(&path);
        }
    }

    #[test]
    fn identical_synced_calendars_do_not_write_again_or_reset_visibility() {
        let store = Store::open_in_memory().unwrap();
        let account = store
            .upsert_google_account("test", "Test", "test-key")
            .unwrap();
        for google in [true, false] {
            let upsert = || {
                if google {
                    store.upsert_google_calendar(account, "remote", "Work", "#123456", true)
                } else {
                    store.upsert_caldav_calendar(account, "remote", "Work", "#123456", true)
                }
                .unwrap()
            };
            let id = upsert();
            store.set_calendar_visible(id, false).unwrap();
            let before = store.conn.total_changes();
            assert_eq!(upsert(), id);
            assert_eq!(
                store.conn.total_changes(),
                before,
                "unchanged calendar wrote again"
            );
            assert!(
                !store
                    .calendars_for_account(account)
                    .unwrap()
                    .iter()
                    .find(|c| c.id == id)
                    .unwrap()
                    .visible
            );
        }
    }

    /// A store holding one event per (title, location, notes) triple given,
    /// each an hour long and a day apart so ordering is unambiguous.
    fn store_with(rows: &[(&str, Option<&str>, Option<&str>)]) -> Store {
        let store = Store::open_in_memory().expect("an in-memory database");
        let base = Local
            .with_ymd_and_hms(2026, 3, 1, 9, 0, 0)
            .single()
            .expect("an unambiguous local time");
        for (index, (title, location, notes)) in rows.iter().enumerate() {
            let start = base + Duration::days(index as i64);
            let mut event = draft(title, start, start + Duration::hours(1));
            event.location = location.map(str::to_string);
            event.notes = notes.map(str::to_string);
            store.create_event(1, &event).expect("the event to store");
        }
        store
    }

    #[test]
    fn recent_locations_suggest_places_this_calendar_has_already_used() {
        let store = store_with(&[
            ("Standup", Some("Suite 210"), None),
            ("Coffee", Some("Blue Bottle, 300 Webster Street"), None),
        ]);

        // Matching anywhere, not just at the start: nobody types an address
        // from its house number.
        assert_eq!(
            store.recent_locations("webster", 6).unwrap(),
            vec!["Blue Bottle, 300 Webster Street"]
        );
    }

    #[test]
    fn a_location_used_twice_is_offered_once_at_its_latest_use() {
        let store = store_with(&[
            ("Old standup", Some("Room A"), None),
            ("Lunch", Some("Room B"), None),
            ("New standup", Some("Room A"), None),
        ]);

        assert_eq!(
            store.recent_locations("room", 6).unwrap(),
            vec!["Room A", "Room B"]
        );
    }

    #[test]
    fn an_empty_fragment_offers_the_most_recent_locations() {
        // What the picker shows the moment the field is focused, before
        // anything has been typed into it.
        let store = store_with(&[
            ("Standup", Some("Room A"), None),
            ("Lunch", Some("Room B"), None),
        ]);

        assert_eq!(
            store.recent_locations("", 6).unwrap(),
            vec!["Room B", "Room A"]
        );
    }

    #[test]
    fn events_with_nothing_in_their_location_suggest_nothing() {
        let store = store_with(&[("Standup", None, None), ("Focus", Some("   "), None)]);

        assert!(store.recent_locations("", 6).unwrap().is_empty());
    }

    #[test]
    fn a_typed_percent_sign_does_not_match_every_location() {
        // LIKE's own wildcard, typed by a user who means the character.
        let store = store_with(&[
            ("Standup", Some("Suite 210"), None),
            ("Sale", Some("50% off tent"), None),
        ]);

        assert_eq!(
            store.recent_locations("%", 6).unwrap(),
            vec!["50% off tent"]
        );
    }

    /// A database in a directory of its own, named for the test that asked for
    /// it so parallel tests never share one. Follows `config.rs`'s temp-file
    /// convention rather than adding a dev-dependency.
    ///
    /// The directory matters: `open_at` locks its parent down to 0700, the way
    /// it does for `~/.local/share/calix`. Handed the bare temp directory it
    /// would be trying to chmod `/tmp`.
    fn temp_db_path(label: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!(
                "calix-store-test-{}-{}-{}",
                std::process::id(),
                label,
                std::thread::current().name().unwrap_or("unnamed")
            ))
            .join("calix.sqlite3")
    }

    fn remove_db(path: &Path) {
        let _ = std::fs::remove_dir_all(path.parent().expect("a database directory"));
    }

    #[test]
    fn a_read_only_store_reads_what_the_writable_one_stored() {
        let path = temp_db_path("ro-reads");
        remove_db(&path);
        let start = Local
            .with_ymd_and_hms(2026, 8, 31, 9, 0, 0)
            .single()
            .expect("an unambiguous local time");
        {
            let store = Store::open_at(&path).expect("a writable store");
            store
                .create_event(1, &draft("Standup", start, start + Duration::hours(1)))
                .expect("the event to store");
        }

        let reader = Store::open_read_only_at(&path).expect("a read-only store");
        let events = reader
            .events_between(start - Duration::hours(1), start + Duration::hours(2))
            .expect("the range to query");

        assert_eq!(titles(&events), ["Standup"]);
        remove_db(&path);
    }

    #[test]
    fn a_read_only_store_cannot_write() {
        let path = temp_db_path("ro-refuses");
        remove_db(&path);
        let start = Local
            .with_ymd_and_hms(2026, 8, 31, 9, 0, 0)
            .single()
            .expect("an unambiguous local time");
        drop(Store::open_at(&path).expect("a writable store"));

        let reader = Store::open_read_only_at(&path).expect("a read-only store");
        assert!(
            reader
                .create_event(1, &draft("Nope", start, start + Duration::hours(1)))
                .is_err()
        );
        remove_db(&path);
    }

    #[test]
    fn a_read_only_store_does_not_conjure_a_missing_database() {
        // The agenda command runs whether or not Calix has ever been opened.
        // Creating an empty database here would answer "no meetings" forever
        // instead of saying the calendar isn't set up yet.
        let path = temp_db_path("ro-missing");
        remove_db(&path);

        assert!(Store::open_read_only_at(&path).is_err());
        assert!(!path.exists());
    }

    fn titles(events: &[Event]) -> Vec<&str> {
        events.iter().map(|event| event.title.as_str()).collect()
    }

    #[test]
    fn search_matches_a_title_regardless_of_case() {
        let store = store_with(&[("Dentist", None, None), ("Standup", None, None)]);
        let found = store.search_events("dent", 20).expect("a search");
        assert_eq!(titles(&found), vec!["Dentist"]);
    }

    #[test]
    fn search_also_looks_in_location_and_notes() {
        let store = store_with(&[
            ("Lunch", Some("Blue Bottle"), None),
            ("Review", None, Some("bring the blue folder")),
            ("Standup", None, None),
        ]);
        let found = store.search_events("blue", 20).expect("a search");
        assert_eq!(titles(&found), vec!["Lunch", "Review"]);
    }

    #[test]
    fn a_literal_percent_does_not_match_every_event() {
        // Unescaped, this is the LIKE wildcard for "anything", so the search
        // would silently return the whole database.
        let store = store_with(&[("Raise 5% budget", None, None), ("Standup", None, None)]);
        let found = store.search_events("%", 20).expect("a search");
        assert_eq!(titles(&found), vec!["Raise 5% budget"]);
    }

    #[test]
    fn a_literal_underscore_does_not_match_any_character() {
        let store = store_with(&[("snake_case rename", None, None), ("Standup", None, None)]);
        let found = store.search_events("_", 20).expect("a search");
        assert_eq!(titles(&found), vec!["snake_case rename"]);
    }

    #[test]
    fn a_literal_backslash_is_found_rather_than_escaping_what_follows() {
        let store = store_with(&[("path\\to\\file", None, None), ("Standup", None, None)]);
        let found = store.search_events("\\", 20).expect("a search");
        assert_eq!(titles(&found), vec!["path\\to\\file"]);
    }

    #[test]
    fn an_empty_search_finds_nothing_rather_than_everything() {
        // "%%" matches every row, so an empty box must be answered before it
        // ever reaches SQL.
        let store = store_with(&[("Dentist", None, None), ("Standup", None, None)]);
        for query in ["", "   ", "\t\n"] {
            assert!(
                store.search_events(query, 20).expect("a search").is_empty(),
                "{query:?} should find nothing"
            );
        }
    }

    #[test]
    fn search_returns_matches_oldest_first_and_honors_the_limit() {
        let store = store_with(&[
            ("Sync one", None, None),
            ("Sync two", None, None),
            ("Sync three", None, None),
        ]);
        let found = store.search_events("sync", 2).expect("a search");
        assert_eq!(titles(&found), vec!["Sync one", "Sync two"]);
    }

    #[test]
    fn search_skips_calendars_hidden_in_the_sidebar() {
        let store = store_with(&[("Dentist", None, None)]);
        store
            .set_calendar_visible(1, false)
            .expect("visibility to update");
        assert!(
            store
                .search_events("dent", 20)
                .expect("a search")
                .is_empty(),
            "a hidden calendar's events must stay hidden in search"
        );
    }

    fn test_account(display_name: &str, provider_account_id: &str) -> Account {
        Account {
            id: 1,
            provider: "google".to_string(),
            provider_account_id: provider_account_id.to_string(),
            display_name: display_name.to_string(),
            token_key: "token:test".to_string(),
            server_url: None,
            last_sync_at: None,
            last_sync_error: None,
        }
    }

    #[test]
    fn an_accounts_label_drops_the_provider_id_when_it_repeats_the_name() {
        // Google names an account after its primary calendar, whose summary is
        // usually the address that is also its id — "a@b.com (a@b.com)" tells
        // the user nothing twice.
        let account = test_account("ian@example.com", "ian@example.com");
        assert_eq!(account.label(), "ian@example.com");
    }

    #[test]
    fn an_accounts_label_keeps_a_provider_id_that_adds_information() {
        let account = test_account("Work", "work-calendar@group.calendar.google.com");
        assert_eq!(
            account.label(),
            "Work (work-calendar@group.calendar.google.com)"
        );
    }

    #[test]
    fn an_accounts_label_ignores_case_and_padding_when_comparing() {
        let account = test_account(" Ian@Example.com ", "ian@example.com");
        assert_eq!(account.label(), "Ian@Example.com");
    }

    #[test]
    fn an_accounts_label_does_not_repeat_a_provider_id_the_name_already_contains() {
        // CalDAV accounts are named "<username> (<host>)", and the username is
        // the provider id — appending it again would read "ian (example.com) (ian)".
        let mut account = test_account("ian (example.com)", "ian");
        account.provider = "caldav".to_string();
        assert_eq!(account.label(), "ian (example.com)");
    }

    #[test]
    fn an_accounts_label_falls_back_to_the_provider_id_when_unnamed() {
        let account = test_account("", "ian@example.com");
        assert_eq!(account.label(), "ian@example.com");
    }

    #[test]
    fn a_subscription_label_does_not_append_its_link() {
        let mut account = test_account("US Holidays", "https://example.com/holidays.ics");
        account.provider = "webcal".to_string();
        assert_eq!(account.label(), "US Holidays");
    }

    #[test]
    fn deleting_an_account_removes_only_its_own_calendars_and_events() {
        let store = Store::open_in_memory().unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);

        let doomed = store
            .upsert_google_account("a@example.com", "a@example.com", "token:a")
            .unwrap();
        let doomed_calendar = store
            .upsert_google_calendar(doomed, "cal-a", "A", "#ff0000", true)
            .unwrap();
        store
            .upsert_google_event(doomed_calendar, "evt-a", &draft("A", start, end), &[])
            .unwrap();

        let keeper = store
            .upsert_google_account("b@example.com", "b@example.com", "token:b")
            .unwrap();
        let keeper_calendar = store
            .upsert_google_calendar(keeper, "cal-b", "B", "#00ff00", true)
            .unwrap();
        store
            .upsert_google_event(keeper_calendar, "evt-b", &draft("B", start, end), &[])
            .unwrap();

        // A purely local event lives on the default calendar, which has no
        // account at all; disconnecting must not reach it.
        store
            .create_event(store.default_calendar_id(), &draft("Local", start, end))
            .unwrap();

        store.delete_account(doomed).unwrap();

        let remaining: Vec<String> = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap()
            .into_iter()
            .map(|event| event.title)
            .collect();
        assert!(!remaining.contains(&"A".to_string()), "{remaining:?}");
        assert!(remaining.contains(&"B".to_string()), "{remaining:?}");
        assert!(remaining.contains(&"Local".to_string()), "{remaining:?}");

        let accounts = store.all_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].id, keeper);
        assert_eq!(accounts[0].provider, "google");
    }

    #[test]
    fn deleting_an_account_twice_is_harmless() {
        let store = Store::open_in_memory().unwrap();
        let id = store
            .upsert_google_account("a@example.com", "a@example.com", "token:a")
            .unwrap();
        store.delete_account(id).unwrap();
        // Disconnecting an already-removed account must not error — the UI can
        // race itself if the dialog is reopened.
        store.delete_account(id).unwrap();
        assert!(store.all_accounts().unwrap().is_empty());
    }

    #[test]
    fn upserting_a_synced_event_reports_the_row_it_wrote() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account("me@example.com", "me@example.com", "token-key")
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-1", "Work", "#ff0000", true)
            .unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 8, 24, 9, 0, 0)
            .single()
            .expect("an unambiguous local time");
        let written = draft("Standup", start, start + Duration::hours(1));

        // Undo needs the row id of an event created on a provider, or taking
        // back that create would reach for some older change instead.
        let id = store
            .upsert_google_event(calendar_id, "evt-1", &written, &[])
            .expect("the event to store");
        assert_eq!(
            store.event_by_id(id).unwrap().map(|event| event.title),
            Some("Standup".to_string())
        );

        let again = store
            .upsert_google_event(calendar_id, "evt-1", &written, &[])
            .expect("the upsert to run again");
        assert_eq!(again, id, "the second upsert updates the same row");
    }

    #[test]
    fn a_draft_taken_back_off_a_stored_event_matches_what_was_written() {
        let store = Store::open_in_memory().unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 8, 24, 9, 0, 0)
            .single()
            .expect("an unambiguous local time");
        let mut written = draft("Standup", start, start + Duration::hours(1));
        written.location = Some("Room 2".to_string());
        written.notes = Some("bring the laptop".to_string());
        written.reminder_minutes = Some(15);
        written.recurrence = Some(Frequency::Weekly);
        // Attendees are deliberately left out: they are written separately by
        // `update_event_attendees` so that editing an event can't wipe what a
        // provider synced. See the attendee round-trip test below.

        let id = store.create_event(1, &written).expect("the event to store");
        let stored = store
            .event_by_id(id)
            .expect("the query to run")
            .expect("the row just written");

        // Undo decides whether a row still holds what it wrote by comparing
        // the fields an edit owns, so a round trip that changed any of them
        // would make every undo refuse itself as stale.
        assert_eq!(stored.draft(), written);
    }

    #[test]
    fn synced_attendees_round_trip_and_survive_a_local_edit() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);
        let invitees = vec![
            Attendee {
                email: "ada@example.com".to_string(),
                name: Some("Ada Lovelace".to_string()),
                status: Some("accepted".to_string()),
                is_self: false,
            },
            Attendee {
                email: "bob@example.com".to_string(),
                name: None,
                status: None,
                is_self: false,
            },
        ];

        store
            .upsert_google_event(calendar_id, "evt-1", &draft("Sync", start, end), &invitees)
            .unwrap();

        let window = (start - Duration::minutes(1), end + Duration::minutes(1));
        let events = store.events_between(window.0, window.1).unwrap();
        assert_eq!(events[0].attendees, invitees);

        // A local edit goes through `update_event`, which never touches the
        // attendees column — the provider's invitee list must survive it.
        store
            .update_event(events[0].id, &draft("Sync (renamed)", start, end))
            .unwrap();
        let events = store.events_between(window.0, window.1).unwrap();
        assert_eq!(events[0].title, "Sync (renamed)");
        assert_eq!(events[0].attendees, invitees);
    }

    #[test]
    fn events_without_attendees_read_back_as_an_empty_list() {
        let store = Store::open_in_memory().unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);
        store
            .create_event(store.default_calendar_id(), &draft("Solo", start, end))
            .unwrap();

        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        assert!(events[0].attendees.is_empty());
    }

    #[test]
    fn create_event_persists_and_reads_back_a_recurrence() {
        let store = Store::open_in_memory().unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 6, 9, 0, 0)
            .single()
            .unwrap();
        let mut weekly = draft("Standup", start, start + Duration::hours(1));
        weekly.recurrence = Some(Frequency::Weekly);
        store
            .create_event(store.default_calendar_id(), &weekly)
            .unwrap();

        let events = store
            .events_between(start - Duration::minutes(1), start + Duration::hours(2))
            .unwrap();
        assert_eq!(events[0].recurrence, Some(Frequency::Weekly));
    }

    #[test]
    fn a_fortnightly_local_event_round_trips_and_lands_on_its_weeks() {
        let store = Store::open_in_memory().unwrap();
        // 2026-07-07 is a Tuesday.
        let base = Local
            .with_ymd_and_hms(2026, 7, 7, 9, 0, 0)
            .single()
            .unwrap();
        let fortnightly = Frequency::from_rrule("FREQ=WEEKLY;INTERVAL=2").unwrap();
        let mut draft = draft("Planning", base, base + Duration::hours(1));
        draft.recurrence = Some(fortnightly);
        store
            .create_event(store.default_calendar_id(), &draft)
            .unwrap();

        let range_start = Local
            .with_ymd_and_hms(2026, 7, 21, 0, 0, 0)
            .single()
            .unwrap();
        let events = store
            .events_between(range_start, range_start + Duration::days(1))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].recurrence, Some(fortnightly));
        assert_eq!(
            events[0].start.date_naive(),
            NaiveDate::from_ymd_opt(2026, 7, 21).unwrap()
        );
    }

    #[test]
    fn a_weekly_local_event_expands_into_weeks_beyond_the_masters_own() {
        let store = Store::open_in_memory().unwrap();
        // 2026-07-02 is a Thursday.
        let base = Local
            .with_ymd_and_hms(2026, 7, 2, 9, 0, 0)
            .single()
            .unwrap();
        let mut weekly = draft("Standup", base, base + Duration::hours(1));
        weekly.recurrence = Some(Frequency::Weekly);
        store
            .create_event(store.default_calendar_id(), &weekly)
            .unwrap();

        // A one-day window two weeks past the master's start still shows it.
        let range_start = Local
            .with_ymd_and_hms(2026, 7, 16, 0, 0, 0)
            .single()
            .unwrap();
        let range_end = Local
            .with_ymd_and_hms(2026, 7, 17, 0, 0, 0)
            .single()
            .unwrap();
        let events = store.events_between(range_start, range_end).unwrap();

        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].start.date_naive(),
            NaiveDate::from_ymd_opt(2026, 7, 16).unwrap()
        );
        assert_eq!(events[0].recurrence, Some(Frequency::Weekly));
    }

    fn weekly_standup(store: &Store) -> (i64, DateTime<Local>) {
        // 2026-07-02 is a Thursday.
        let base = Local
            .with_ymd_and_hms(2026, 7, 2, 9, 0, 0)
            .single()
            .unwrap();
        let mut weekly = draft("Standup", base, base + Duration::hours(1));
        weekly.recurrence = Some(Frequency::Weekly);
        let id = store
            .create_event(store.default_calendar_id(), &weekly)
            .unwrap();
        (id, base)
    }

    fn titles_between(store: &Store, from: NaiveDate, to: NaiveDate) -> Vec<(NaiveDate, String)> {
        let events = store
            .events_between(day_start(from), day_start(to))
            .unwrap();
        events
            .into_iter()
            .map(|event| (event.start.date_naive(), event.title))
            .collect()
    }

    #[test]
    fn editing_one_occurrence_of_a_local_series_leaves_the_other_weeks() {
        let store = Store::open_in_memory().unwrap();
        let (id, base) = weekly_standup(&store);
        let third = base + Duration::weeks(2);
        let mut moved = draft(
            "Special",
            third + Duration::hours(2),
            third + Duration::hours(3),
        );
        moved.notes = Some("just this one".to_string());
        store.save_occurrence(id, third, &moved).unwrap();

        assert_eq!(
            titles_between(
                &store,
                NaiveDate::from_ymd_opt(2026, 7, 1).unwrap(),
                NaiveDate::from_ymd_opt(2026, 7, 31).unwrap(),
            ),
            vec![
                (
                    NaiveDate::from_ymd_opt(2026, 7, 2).unwrap(),
                    "Standup".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 9).unwrap(),
                    "Standup".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 16).unwrap(),
                    "Special".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 23).unwrap(),
                    "Standup".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 30).unwrap(),
                    "Standup".into()
                ),
            ]
        );
        let special = store
            .events_between(
                day_start(third.date_naive()),
                day_start(third.date_naive() + Duration::days(1)),
            )
            .unwrap();
        assert_eq!(special.len(), 1);
        assert_eq!(special[0].start, third + Duration::hours(2));
        assert_eq!(special[0].instance_of, Some(id));
        assert_eq!(special[0].original_start, Some(third));
        assert_eq!(special[0].notes.as_deref(), Some("just this one"));
        assert_eq!(special[0].recurrence, None);
    }

    #[test]
    fn skipping_one_occurrence_of_a_local_series_hides_only_that_date() {
        let store = Store::open_in_memory().unwrap();
        let (id, base) = weekly_standup(&store);
        let second = base + Duration::weeks(1);
        let mut skipped = draft("Standup", second, second + Duration::hours(1));
        skipped.cancelled = true;
        store.save_occurrence(id, second, &skipped).unwrap();

        assert_eq!(
            titles_between(
                &store,
                NaiveDate::from_ymd_opt(2026, 7, 1).unwrap(),
                NaiveDate::from_ymd_opt(2026, 7, 24).unwrap(),
            ),
            vec![
                (
                    NaiveDate::from_ymd_opt(2026, 7, 2).unwrap(),
                    "Standup".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 16).unwrap(),
                    "Standup".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 23).unwrap(),
                    "Standup".into()
                ),
            ]
        );
    }

    #[test]
    fn moving_a_local_series_keeps_an_override_on_the_shifted_date() {
        let store = Store::open_in_memory().unwrap();
        let (id, base) = weekly_standup(&store);
        let third = base + Duration::weeks(2);
        let special = draft("Special", third, third + Duration::hours(1));
        store.save_occurrence(id, third, &special).unwrap();

        let master = store.event_by_id(id).unwrap().unwrap();
        let mut shifted = master.draft();
        shifted.start = base + Duration::days(1);
        shifted.end = shifted.start + Duration::hours(1);
        store.update_event(id, &shifted).unwrap();

        assert_eq!(
            titles_between(
                &store,
                NaiveDate::from_ymd_opt(2026, 7, 1).unwrap(),
                NaiveDate::from_ymd_opt(2026, 8, 1).unwrap(),
            ),
            vec![
                (
                    NaiveDate::from_ymd_opt(2026, 7, 3).unwrap(),
                    "Standup".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 10).unwrap(),
                    "Standup".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 17).unwrap(),
                    "Special".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 24).unwrap(),
                    "Standup".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 31).unwrap(),
                    "Standup".into()
                ),
            ]
        );
    }

    #[test]
    fn an_all_events_edit_renames_the_series_and_keeps_an_override_title() {
        let store = Store::open_in_memory().unwrap();
        let (id, base) = weekly_standup(&store);
        let second = base + Duration::weeks(1);
        store
            .save_occurrence(
                id,
                second,
                &draft("Special", second, second + Duration::hours(1)),
            )
            .unwrap();
        let master = store.event_by_id(id).unwrap().unwrap();
        let third = base + Duration::weeks(2);
        let occurrence = store
            .events_between(
                day_start(third.date_naive()),
                day_start(third.date_naive() + Duration::days(1)),
            )
            .unwrap()
            .pop()
            .unwrap();
        let mut form = occurrence.draft();
        form.title = "Moved".to_string();
        form.location = Some("Room 2".to_string());
        form.start = third + Duration::days(1);
        form.end = form.start + Duration::hours(1);
        form.recurrence = master.recurrence;

        store
            .update_event(id, &series_edit(&master, &occurrence, &form))
            .unwrap();

        assert_eq!(
            titles_between(
                &store,
                NaiveDate::from_ymd_opt(2026, 7, 1).unwrap(),
                NaiveDate::from_ymd_opt(2026, 8, 1).unwrap(),
            ),
            vec![
                (NaiveDate::from_ymd_opt(2026, 7, 3).unwrap(), "Moved".into()),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 10).unwrap(),
                    "Special".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 17).unwrap(),
                    "Moved".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 24).unwrap(),
                    "Moved".into()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 7, 31).unwrap(),
                    "Moved".into()
                ),
            ]
        );
        let master = store.event_by_id(id).unwrap().unwrap();
        assert_eq!(master.location.as_deref(), Some("Room 2"));
        assert_eq!(master.recurrence, Some(Frequency::Weekly));
    }

    /// A weekly series whose second and third weeks are each renamed.
    fn standup_with_two_neighbouring_exceptions(store: &Store, first: i64, second: i64) -> i64 {
        let (id, base) = weekly_standup(store);
        for week in [first, second] {
            let at = base + Duration::weeks(week);
            let special = draft(&format!("Special {week}"), at, at + Duration::hours(1));
            store.save_occurrence(id, at, &special).unwrap();
        }
        id
    }

    fn july_titles(store: &Store) -> Vec<(NaiveDate, String)> {
        titles_between(
            store,
            NaiveDate::from_ymd_opt(2026, 7, 1).unwrap(),
            NaiveDate::from_ymd_opt(2026, 7, 24).unwrap(),
        )
    }

    fn july(day: u32, title: &str) -> (NaiveDate, String) {
        (
            NaiveDate::from_ymd_opt(2026, 7, day).unwrap(),
            title.to_string(),
        )
    }

    #[test]
    fn moving_a_series_onto_its_next_exception_takes_both_exceptions_along() {
        // The exceptions sit a week apart and the series moves a week later,
        // so the first one lands exactly where the second one was.
        let store = Store::open_in_memory().unwrap();
        let id = standup_with_two_neighbouring_exceptions(&store, 1, 2);
        let master = store.event_by_id(id).unwrap().unwrap();
        let mut moved = master.draft();
        moved.start = master.start + Duration::weeks(1);
        moved.end = master.end + Duration::weeks(1);

        store.update_event(id, &moved).unwrap();

        assert_eq!(
            july_titles(&store),
            vec![
                july(9, "Standup"),
                july(16, "Special 1"),
                july(23, "Special 2")
            ]
        );
    }

    #[test]
    fn moving_a_series_back_onto_an_earlier_exception_takes_both_along() {
        // Same collision from the other side: the later exception was written
        // first, so it is the first row the shift reaches.
        let store = Store::open_in_memory().unwrap();
        let id = standup_with_two_neighbouring_exceptions(&store, 3, 2);
        let master = store.event_by_id(id).unwrap().unwrap();
        let mut moved = master.draft();
        moved.start = master.start - Duration::weeks(1);
        moved.end = master.end - Duration::weeks(1);

        store.update_event(id, &moved).unwrap();

        assert_eq!(
            july_titles(&store),
            vec![
                july(2, "Standup"),
                july(9, "Special 2"),
                july(16, "Special 3"),
                july(23, "Standup")
            ]
        );
    }

    #[test]
    fn a_series_move_that_cannot_shift_its_exceptions_moves_nothing() {
        let store = Store::open_in_memory().unwrap();
        let id = standup_with_two_neighbouring_exceptions(&store, 1, 2);
        let before = july_titles(&store);
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER refuse_exceptions BEFORE UPDATE ON events
                 WHEN OLD.series_event_id IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        let master = store.event_by_id(id).unwrap().unwrap();
        let mut moved = master.draft();
        moved.start = master.start + Duration::days(1);
        moved.end = master.end + Duration::days(1);

        assert!(store.update_event(id, &moved).is_err());

        assert_eq!(july_titles(&store), before);
    }

    #[test]
    fn a_series_delete_that_fails_keeps_its_exceptions() {
        let store = Store::open_in_memory().unwrap();
        let id = standup_with_two_neighbouring_exceptions(&store, 1, 2);
        let before = july_titles(&store);
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER refuse_series BEFORE DELETE ON events
                 WHEN OLD.recurrence IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();

        assert!(store.delete_event(id).is_err());

        assert_eq!(july_titles(&store), before);
    }

    #[test]
    fn deleting_a_local_series_removes_its_occurrence_overrides() {
        let store = Store::open_in_memory().unwrap();
        let (id, base) = weekly_standup(&store);
        let third = base + Duration::weeks(2);
        let special = draft("Special", third, third + Duration::hours(1));
        store.save_occurrence(id, third, &special).unwrap();

        store.delete_event(id).unwrap();

        assert!(
            titles_between(
                &store,
                NaiveDate::from_ymd_opt(2026, 7, 1).unwrap(),
                NaiveDate::from_ymd_opt(2026, 7, 31).unwrap(),
            )
            .is_empty()
        );
    }

    #[test]
    fn a_recurring_all_day_event_does_not_spill_past_its_calendar_day() {
        let store = Store::open_in_memory().unwrap();
        let midnight = |month, day| day_start(NaiveDate::from_ymd_opt(2026, month, day).unwrap());
        // The master spans the 25-hour fall-back day in US timezones.
        let mut daily = draft("Holiday", midnight(11, 1), midnight(11, 2));
        daily.all_day = true;
        daily.recurrence = Some(Frequency::Daily);
        store.create_event(1, &daily).unwrap();

        let events = store
            .events_between(midnight(11, 3), midnight(11, 4))
            .unwrap();
        assert_eq!(events.len(), 1, "yesterday's occurrence ended at midnight");
        assert_eq!(events[0].start, midnight(11, 3));
        assert_eq!(events[0].end, midnight(11, 4));
    }

    #[test]
    fn a_recurring_all_day_event_still_overlaps_the_last_hour_of_its_day() {
        let store = Store::open_in_memory().unwrap();
        let midnight = |month, day| day_start(NaiveDate::from_ymd_opt(2026, month, day).unwrap());
        // The master's elapsed duration is only 23 hours across spring-forward.
        let mut daily = draft("Holiday", midnight(3, 8), midnight(3, 9));
        daily.all_day = true;
        daily.recurrence = Some(Frequency::Daily);
        store.create_event(1, &daily).unwrap();

        let end = midnight(3, 11);
        let events = store
            .events_between(end - Duration::minutes(30), end)
            .unwrap();
        assert_eq!(events.len(), 1, "all-day lasts until the next midnight");
        assert_eq!(events[0].start, midnight(3, 10));
        assert_eq!(events[0].end, end);
    }

    #[test]
    fn a_one_off_event_reads_back_with_no_recurrence() {
        let store = Store::open_in_memory().unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 6, 9, 0, 0)
            .single()
            .unwrap();
        store
            .create_event(
                store.default_calendar_id(),
                &draft("Once", start, start + Duration::hours(1)),
            )
            .unwrap();

        let events = store
            .events_between(start - Duration::minutes(1), start + Duration::hours(2))
            .unwrap();
        assert_eq!(events[0].recurrence, None);
    }

    #[test]
    fn events_are_stored_as_utc_z_timestamps() {
        let store = Store::open_in_memory().unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 6, 9, 0, 0)
            .single()
            .unwrap();
        let id = store
            .create_event(
                store.default_calendar_id(),
                &draft("Meeting", start, start + Duration::hours(1)),
            )
            .unwrap();

        let (start_at, end_at): (String, String) = store
            .conn
            .query_row(
                "SELECT start_at, end_at FROM events WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();

        assert_eq!(start_at, stored_timestamp(&start));
        assert!(start_at.ends_with('Z'));
        assert!(end_at.ends_with('Z'));

        // Round-trips back to the same instant through events_between.
        let events = store
            .events_between(start - Duration::minutes(1), start + Duration::hours(2))
            .unwrap();
        assert_eq!(events[0].start, start);
    }

    #[test]
    fn migration_normalizes_legacy_local_offset_timestamps() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute(
                "INSERT INTO events (calendar_id, title, start_at, end_at)
                 VALUES (?1, 'Legacy', '2026-11-01T01:30:00-04:00', '2026-11-01T02:30:00-05:00')",
                params![store.default_calendar_id()],
            )
            .unwrap();

        normalize_event_timestamps(&store.conn).unwrap();

        let (start_at, end_at): (String, String) = store
            .conn
            .query_row(
                "SELECT start_at, end_at FROM events WHERE title = 'Legacy'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(start_at, "2026-11-01T05:30:00Z");
        assert_eq!(end_at, "2026-11-01T07:30:00Z");
    }

    #[test]
    fn normalized_timestamp_leaves_normalized_and_invalid_text_alone() {
        assert_eq!(normalized_timestamp("2026-11-01T05:30:00Z"), None);
        assert_eq!(normalized_timestamp("not a timestamp"), None);
        assert_eq!(
            normalized_timestamp("2026-11-01T01:30:00-04:00").as_deref(),
            Some("2026-11-01T05:30:00Z")
        );
    }

    #[test]
    fn create_list_update_delete_roundtrip() {
        let store = Store::open_in_memory().unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);
        let calendar_id = store.default_calendar_id();

        let id = store
            .create_event(calendar_id, &draft("Test", start, end))
            .unwrap();
        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, id);
        assert_eq!(events[0].title, "Test");
        assert_eq!(events[0].calendar_name, "Local");
        assert_eq!(events[0].calendar_color, "#3584e4");
        assert_eq!(events[0].account_provider, None);

        let mut updated = draft("Updated", start, end);
        updated.location = Some("Home".to_string());
        store.update_event(id, &updated).unwrap();
        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        assert_eq!(events[0].title, "Updated");
        assert_eq!(events[0].location.as_deref(), Some("Home"));

        store.delete_event(id).unwrap();
        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn app_settings_roundtrip() {
        let store = Store::open_in_memory().unwrap();

        assert_eq!(store.setting("view_mode").unwrap(), None);
        store.set_setting("view_mode", "week").unwrap();
        assert_eq!(store.setting("view_mode").unwrap().as_deref(), Some("week"));
        store.set_setting("view_mode", "day").unwrap();
        assert_eq!(store.setting("view_mode").unwrap().as_deref(), Some("day"));
    }

    #[test]
    fn a_sidebar_group_is_open_until_it_is_folded() {
        let store = Store::open_in_memory().unwrap();
        assert!(!store.sidebar_group_folded(SidebarGroup::Account(3)));
        assert!(!store.sidebar_group_folded(SidebarGroup::Local));
    }

    #[test]
    fn folding_one_account_leaves_the_others_open() {
        let store = Store::open_in_memory().unwrap();
        store
            .set_sidebar_group_folded(SidebarGroup::Account(3), true)
            .unwrap();
        assert!(store.sidebar_group_folded(SidebarGroup::Account(3)));
        assert!(!store.sidebar_group_folded(SidebarGroup::Account(30)));
        assert!(!store.sidebar_group_folded(SidebarGroup::Local));
    }

    #[test]
    fn unfolding_a_group_keeps_the_rest_folded() {
        let store = Store::open_in_memory().unwrap();
        store
            .set_sidebar_group_folded(SidebarGroup::Account(3), true)
            .unwrap();
        store
            .set_sidebar_group_folded(SidebarGroup::Local, true)
            .unwrap();
        store
            .set_sidebar_group_folded(SidebarGroup::Account(3), false)
            .unwrap();
        assert!(!store.sidebar_group_folded(SidebarGroup::Account(3)));
        assert!(store.sidebar_group_folded(SidebarGroup::Local));
    }

    #[test]
    fn folding_a_group_twice_records_it_once() {
        let store = Store::open_in_memory().unwrap();
        store
            .set_sidebar_group_folded(SidebarGroup::Local, true)
            .unwrap();
        store
            .set_sidebar_group_folded(SidebarGroup::Local, true)
            .unwrap();
        store
            .set_sidebar_group_folded(SidebarGroup::Local, false)
            .unwrap();
        assert!(!store.sidebar_group_folded(SidebarGroup::Local));
    }

    #[test]
    fn events_between_excludes_non_overlapping_ranges() {
        let store = Store::open_in_memory().unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);
        let calendar_id = store.default_calendar_id();

        store
            .create_event(
                calendar_id,
                &draft(
                    "Next week",
                    start + Duration::days(7),
                    end + Duration::days(7),
                ),
            )
            .unwrap();

        let events = store.events_between(start, end).unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn events_between_excludes_hidden_calendars() {
        let store = Store::open_in_memory().unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);
        let calendar_id = store.default_calendar_id();

        store
            .create_event(calendar_id, &draft("Hidden", start, end))
            .unwrap();
        store.set_calendar_visible(calendar_id, false).unwrap();

        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        assert!(events.is_empty());

        store.set_calendar_visible(calendar_id, true).unwrap();
        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Hidden");
    }

    #[test]
    fn list_calendars_returns_visibility_and_source_ids() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let google_calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        store
            .set_calendar_visible(google_calendar_id, false)
            .unwrap();

        let local = store.local_calendars().unwrap();
        let remote = store.calendars_for_account(account_id).unwrap();

        assert_eq!(local.len(), 1);
        assert!(local[0].visible);
        assert_eq!(remote.len(), 1);
        assert!(!remote[0].visible);
        assert_eq!(remote[0].google_calendar_id.as_deref(), Some("cal-abc"));
    }

    #[test]
    fn upsert_google_calendar_is_idempotent_by_google_id() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let id1 = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        let id2 = store
            .upsert_google_calendar(account_id, "cal-abc", "Work Renamed", "#00ff00", true)
            .unwrap();
        assert_eq!(id1, id2);

        let (name, color) = store.calendar_row(id1).unwrap();
        assert_eq!(name, "Work Renamed");
        assert_eq!(color, "#00ff00");
    }

    #[test]
    fn upsert_google_calendar_sets_initial_visibility_but_preserves_user_choice() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();

        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", false)
            .unwrap();
        assert!(!store.calendars_for_account(account_id).unwrap()[0].visible);

        store.set_calendar_visible(calendar_id, true).unwrap();
        store
            .upsert_google_calendar(account_id, "cal-abc", "Work Renamed", "#00ff00", false)
            .unwrap();

        let calendar = store.calendars_for_account(account_id).unwrap().remove(0);
        assert!(calendar.visible);
        assert_eq!(calendar.name, "Work Renamed");
        assert_eq!(calendar.color, "#00ff00");
    }

    #[test]
    fn upsert_google_calendar_is_scoped_to_account() {
        let store = Store::open_in_memory().unwrap();
        let first_account_id = store
            .upsert_google_account("first@example.com", "First", "google-refresh-token:first")
            .unwrap();
        let second_account_id = store
            .upsert_google_account(
                "second@example.com",
                "Second",
                "google-refresh-token:second",
            )
            .unwrap();

        let first_calendar_id = store
            .upsert_google_calendar(
                first_account_id,
                "primary",
                "First primary",
                "#ff0000",
                true,
            )
            .unwrap();
        let second_calendar_id = store
            .upsert_google_calendar(
                second_account_id,
                "primary",
                "Second primary",
                "#00ff00",
                true,
            )
            .unwrap();

        assert_ne!(first_calendar_id, second_calendar_id);
    }

    #[test]
    fn upsert_google_calendar_claims_legacy_unscoped_calendar() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute(
                "INSERT INTO calendars (name, color, google_calendar_id)
                 VALUES ('Legacy Work', '#000000', 'cal-abc')",
                [],
            )
            .unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();

        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();

        let calendars: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM calendars WHERE google_calendar_id = 'cal-abc'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let (name, color) = store.calendar_row(calendar_id).unwrap();
        assert_eq!(calendars, 1);
        assert_eq!(name, "Work");
        assert_eq!(color, "#ff0000");
    }

    #[test]
    fn upsert_google_event_updates_in_place_and_marks_google_source() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);

        store
            .upsert_google_event(calendar_id, "evt-1", &draft("Standup", start, end), &[])
            .unwrap();
        store
            .upsert_google_event(
                calendar_id,
                "evt-1",
                &draft("Standup (moved)", start, end),
                &[],
            )
            .unwrap();

        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Standup (moved)");
        assert_eq!(events[0].calendar_name, "Work");
        assert_eq!(events[0].account_provider.as_deref(), Some("google"));
        assert_eq!(events[0].google_event_id.as_deref(), Some("evt-1"));
    }

    #[test]
    fn upsert_caldav_event_updates_in_place_and_marks_caldav_source() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_icloud_account(
                "person@example.com",
                "person@example.com",
                "icloud-app-password:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_caldav_calendar(account_id, "/calendars/work/", "Work", "#ff9500", true)
            .unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);

        store
            .upsert_caldav_event(
                calendar_id,
                "/calendars/work/evt-1.ics",
                &draft("Lunch", start, end),
                &[],
            )
            .unwrap();
        store
            .upsert_caldav_event(
                calendar_id,
                "/calendars/work/evt-1.ics",
                &draft("Lunch (moved)", start, end),
                &[],
            )
            .unwrap();

        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Lunch (moved)");
        assert_eq!(
            events[0].icloud_event_id.as_deref(),
            Some("/calendars/work/evt-1.ics")
        );
    }

    #[test]
    fn a_row_with_an_unreadable_timestamp_is_skipped_rather_than_fatal() {
        let store = Store::open_in_memory().unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 10, 0, 0)
            .single()
            .unwrap();
        let end = start + Duration::hours(1);
        store
            .create_event(store.default_calendar_id(), &draft("Readable", start, end))
            .unwrap();
        // Nothing in this app writes a timestamp like that; a hand-edited row, a
        // half-applied migration or a partial restore can still leave one.
        store
            .conn
            .execute(
                "INSERT INTO events (calendar_id, title, start_at, end_at, all_day)
                 VALUES (?1, 'Corrupt', 'not a timestamp', ?2, 0)",
                params![store.default_calendar_id(), stored_timestamp(&end)],
            )
            .unwrap();

        let events = store
            .events_between(start - Duration::hours(1), end)
            .expect("one bad row must not fail the whole query");
        assert_eq!(
            events.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(),
            ["Readable"]
        );
        // "r" is in both titles, so search would return the corrupt row too if
        // the skip only covered the range query.
        let found = store.search_events("r", 20).unwrap();
        assert_eq!(
            found.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(),
            ["Readable"]
        );
    }

    #[test]
    fn reminder_minutes_round_trip_through_create_and_read() {
        let store = Store::open_in_memory().unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 10, 0, 0)
            .single()
            .unwrap();
        let mut with_alert = draft("Dentist", start, start + Duration::hours(1));
        with_alert.reminder_minutes = Some(30);
        store
            .create_event(store.default_calendar_id(), &with_alert)
            .unwrap();

        let events = store
            .events_between(start - Duration::hours(1), start + Duration::hours(2))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reminder_minutes, Some(30));
    }

    #[test]
    fn sync_upsert_preserves_a_locally_set_reminder() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_icloud_account(
                "person@example.com",
                "person@example.com",
                "icloud-app-password:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_caldav_calendar(account_id, "/calendars/work/", "Work", "#ff9500", true)
            .unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 12, 0, 0)
            .single()
            .unwrap();
        let end = start + Duration::hours(1);
        store
            .upsert_caldav_event(
                calendar_id,
                "/calendars/work/evt-1.ics",
                &draft("Lunch", start, end),
                &[],
            )
            .unwrap();

        // The user picks an alert on the synced event locally…
        let events = store
            .events_between(start - end.signed_duration_since(start), end)
            .unwrap();
        let mut with_alert = draft("Lunch", start, end);
        with_alert.reminder_minutes = Some(10);
        store.update_event(events[0].id, &with_alert).unwrap();

        // …then the next sync rewrites the row from the remote copy.
        store
            .upsert_caldav_event(
                calendar_id,
                "/calendars/work/evt-1.ics",
                &draft("Lunch (moved)", start, end),
                &[],
            )
            .unwrap();

        let events = store
            .events_between(start - Duration::hours(1), end)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Lunch (moved)");
        assert_eq!(events[0].reminder_minutes, Some(10));
    }

    #[test]
    fn creating_a_google_event_stores_the_alert_the_user_chose() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 14, 0, 0)
            .single()
            .unwrap();
        let end = start + Duration::hours(1);
        let mut with_alert = draft("Review", start, end);
        with_alert.reminder_minutes = Some(15);

        // The row Calix caches right after creating the event on Google is the
        // only copy of the alert — nothing sends it to the server, and the sync
        // that follows deliberately leaves the column alone.
        store
            .upsert_google_event(calendar_id, "evt-new", &with_alert, &[])
            .unwrap();

        let events = store
            .events_between(start - Duration::hours(1), end)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reminder_minutes, Some(15));
    }

    #[test]
    fn creating_a_caldav_event_stores_the_alert_the_user_chose() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_icloud_account(
                "person@example.com",
                "person@example.com",
                "icloud-app-password:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_caldav_calendar(account_id, "/calendars/work/", "Work", "#ff9500", true)
            .unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 14, 0, 0)
            .single()
            .unwrap();
        let end = start + Duration::hours(1);
        let mut with_alert = draft("Review", start, end);
        with_alert.reminder_minutes = Some(15);

        store
            .upsert_caldav_event(calendar_id, "/calendars/work/new.ics", &with_alert, &[])
            .unwrap();

        let events = store
            .events_between(start - Duration::hours(1), end)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reminder_minutes, Some(15));
    }

    #[test]
    fn expanded_recurring_occurrences_carry_the_masters_reminder() {
        let store = Store::open_in_memory().unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 6, 9, 0, 0)
            .single()
            .unwrap();
        let mut daily = draft("Standup", start, start + Duration::hours(1));
        daily.recurrence = Some(Frequency::Daily);
        daily.reminder_minutes = Some(5);
        store
            .create_event(store.default_calendar_id(), &daily)
            .unwrap();

        let window_start = start + Duration::days(10);
        let events = store
            .events_between(window_start, window_start + Duration::days(1))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reminder_minutes, Some(5));
    }

    #[test]
    fn last_alert_check_round_trips_through_settings() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.last_alert_check().unwrap().is_none());
        let when = Local
            .with_ymd_and_hms(2026, 8, 21, 9, 0, 0)
            .single()
            .unwrap();
        store.set_last_alert_check(when).unwrap();
        let stored = store.last_alert_check().unwrap().unwrap();
        assert_eq!(stored.timestamp(), when.timestamp());
    }

    #[test]
    fn an_upsert_the_local_edit_guard_skipped_still_reports_that_row() {
        // The guard makes the `DO UPDATE` conditional, so `RETURNING` hands
        // back nothing when it bites. The row is still the one this Google id
        // names, and undo asks for an event by the id its create reported.
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account("me@example.com", "me@example.com", "token-key")
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-1", "Work", "#ff0000", true)
            .unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 8, 24, 9, 0, 0)
            .single()
            .expect("an unambiguous local time");
        let end = start + Duration::hours(1);

        let id = store
            .upsert_google_event(calendar_id, "evt-1", &draft("Standup", start, end), &[])
            .expect("the event to store");
        store.mark_local_edit(id).unwrap();

        let protected = store
            .upsert_google_event(
                calendar_id,
                "evt-1",
                &draft("Standup (from server)", start, end),
                &[],
            )
            .expect("the upsert to run against a protected row");

        assert_eq!(protected, id, "a protected row still names itself");
        assert_eq!(
            store.event_by_id(id).unwrap().map(|event| event.title),
            Some("Standup".to_string()),
            "and the local edit survived"
        );
    }

    #[test]
    fn a_sync_upsert_does_not_clobber_an_unpushed_local_edit() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 12, 0, 0)
            .single()
            .unwrap();
        let end = start + Duration::hours(1);
        store
            .upsert_google_event(calendar_id, "evt-1", &draft("Lunch", start, end), &[])
            .unwrap();
        let id = store
            .events_between(start - Duration::hours(1), end)
            .unwrap()[0]
            .id;
        let moved = start + Duration::hours(1);
        store
            .update_event(id, &draft("Lunch", moved, moved + Duration::hours(1)))
            .unwrap();
        store.mark_local_edit(id).unwrap();

        store
            .upsert_google_event(
                calendar_id,
                "evt-1",
                &draft("Lunch (from server)", start, end),
                &[],
            )
            .unwrap();

        let events = store
            .events_between(start - Duration::hours(1), moved + Duration::hours(2))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Lunch");
        assert_eq!(events[0].start, moved);

        store.clear_local_edit(id).unwrap();
        store
            .upsert_google_event(
                calendar_id,
                "evt-1",
                &draft("Lunch (from server)", start, end),
                &[],
            )
            .unwrap();
        let events = store
            .events_between(start - Duration::hours(1), end + Duration::hours(1))
            .unwrap();
        assert_eq!(events[0].title, "Lunch (from server)");
        assert_eq!(events[0].start, start);
    }

    #[test]
    fn prune_preserves_an_unpushed_local_edit() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 12, 0, 0)
            .single()
            .unwrap();
        let end = start + Duration::hours(1);
        store
            .upsert_google_event(calendar_id, "evt-1", &draft("Lunch", start, end), &[])
            .unwrap();
        let id = store
            .events_between(start - Duration::hours(1), end)
            .unwrap()[0]
            .id;
        store.mark_local_edit(id).unwrap();
        store
            .prune_google_events(
                calendar_id,
                &["other".to_string()],
                start - Duration::hours(1),
                end + Duration::hours(1),
            )
            .unwrap();
        let events = store
            .events_between(start - Duration::hours(1), end)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Lunch");
    }

    #[test]
    fn expanded_caldav_instances_inherit_the_masters_reminder() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_icloud_account(
                "person@example.com",
                "person@example.com",
                "icloud-app-password:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_caldav_calendar(account_id, "/calendars/work/", "Work", "#ff9500", true)
            .unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 9, 0, 0)
            .single()
            .unwrap();
        let end = start + Duration::hours(1);
        let mut with_alert = draft("Standup", start, end);
        with_alert.reminder_minutes = Some(10);
        store
            .upsert_caldav_event(calendar_id, "/calendars/work/standup.ics", &with_alert, &[])
            .unwrap();

        let occurrence = start + Duration::days(7);
        store
            .upsert_caldav_event(
                calendar_id,
                "/calendars/work/standup.ics#20260727T090000Z",
                &draft("Standup", occurrence, occurrence + Duration::hours(1)),
                &[],
            )
            .unwrap();
        store
            .prune_caldav_events(
                calendar_id,
                &["/calendars/work/standup.ics#20260727T090000Z".to_string()],
                &[],
                start - Duration::hours(1),
                occurrence + Duration::hours(2),
            )
            .unwrap();

        let events = store
            .events_between(
                occurrence - Duration::hours(1),
                occurrence + Duration::hours(2),
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reminder_minutes, Some(10));
        assert_eq!(
            events[0].icloud_event_id.as_deref(),
            Some("/calendars/work/standup.ics#20260727T090000Z")
        );
    }

    #[test]
    fn expanded_google_instances_inherit_the_series_reminder() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 9, 0, 0)
            .single()
            .unwrap();
        let end = start + Duration::hours(1);
        let mut with_alert = draft("Standup", start, end);
        with_alert.reminder_minutes = Some(15);
        store
            .upsert_google_event(calendar_id, "series-1", &with_alert, &[])
            .unwrap();

        let occurrence = start + Duration::days(7);
        store
            .upsert_google_event_from_series(
                calendar_id,
                "series-1_20260727T130000Z",
                Some("series-1"),
                &draft("Standup", occurrence, occurrence + Duration::hours(1)),
                &[],
            )
            .unwrap();
        store
            .prune_google_events(
                calendar_id,
                &["series-1_20260727T130000Z".to_string()],
                start - Duration::hours(1),
                occurrence + Duration::hours(2),
            )
            .unwrap();

        let events = store
            .events_between(
                occurrence - Duration::hours(1),
                occurrence + Duration::hours(2),
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reminder_minutes, Some(15));
        assert_eq!(
            events[0].google_event_id.as_deref(),
            Some("series-1_20260727T130000Z")
        );
    }

    #[test]
    fn a_google_occurrence_synced_after_the_master_was_pruned_inherits_from_a_sibling() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 9, 0, 0)
            .single()
            .unwrap();
        let mut with_alert = draft("Standup", start, start + Duration::hours(1));
        with_alert.reminder_minutes = Some(15);
        store
            .upsert_google_event(calendar_id, "series-1", &with_alert, &[])
            .unwrap();
        let first = start + Duration::days(7);
        store
            .upsert_google_event_from_series(
                calendar_id,
                "series-1_20260727T130000Z",
                Some("series-1"),
                &draft("Standup", first, first + Duration::hours(1)),
                &[],
            )
            .unwrap();
        store
            .prune_google_events(
                calendar_id,
                &["series-1_20260727T130000Z".to_string()],
                start - Duration::hours(1),
                first + Duration::hours(2),
            )
            .unwrap();

        // A later sync window reaches the next week; the master row is gone.
        let next = first + Duration::days(7);
        store
            .upsert_google_event_from_series(
                calendar_id,
                "series-1_20260803T130000Z",
                Some("series-1"),
                &draft("Standup", next, next + Duration::hours(1)),
                &[],
            )
            .unwrap();

        let events = store
            .events_between(next - Duration::hours(1), next + Duration::hours(2))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reminder_minutes, Some(15));
    }

    #[test]
    fn a_caldav_occurrence_synced_after_the_master_was_pruned_inherits_from_a_sibling() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_icloud_account(
                "person@example.com",
                "person@example.com",
                "icloud-app-password:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_caldav_calendar(account_id, "/calendars/work/", "Work", "#ff9500", true)
            .unwrap();
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 9, 0, 0)
            .single()
            .unwrap();
        let href = "/calendars/work/standup.ics";
        let mut with_alert = draft("Standup", start, start + Duration::hours(1));
        with_alert.reminder_minutes = Some(15);
        store
            .upsert_caldav_event(calendar_id, href, &with_alert, &[])
            .unwrap();
        let first = start + Duration::days(7);
        let first_id = format!("{href}#20260727T140000Z");
        store
            .upsert_caldav_event(
                calendar_id,
                &first_id,
                &draft("Standup", first, first + Duration::hours(1)),
                &[],
            )
            .unwrap();
        store
            .prune_caldav_events(
                calendar_id,
                std::slice::from_ref(&first_id),
                &[],
                start - Duration::hours(1),
                first + Duration::hours(2),
            )
            .unwrap();

        let next = first + Duration::days(7);
        store
            .upsert_caldav_event(
                calendar_id,
                &format!("{href}#20260803T140000Z"),
                &draft("Standup", next, next + Duration::hours(1)),
                &[],
            )
            .unwrap();

        let events = store
            .events_between(next - Duration::hours(1), next + Duration::hours(2))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reminder_minutes, Some(15));
    }

    fn google_calendar(store: &Store) -> i64 {
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap()
    }

    #[test]
    fn a_sync_that_fetched_before_a_local_save_does_not_overwrite_it() {
        let store = Store::open_in_memory().unwrap();
        let calendar_id = google_calendar(&store);
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 9, 0, 0)
            .single()
            .unwrap();
        let title_a = draft("Title A", start, start + Duration::hours(1));
        let id = store
            .upsert_google_event(calendar_id, "evt-1", &title_a, &[])
            .unwrap();

        // A background sync downloads A, then the editor saves B.
        store.begin_sync_fetch();
        let title_b = draft("Title B", start, start + Duration::hours(1));
        store.update_event(id, &title_b).unwrap();
        store
            .upsert_google_event_from_series(calendar_id, "evt-1", None, &title_a, &[])
            .unwrap();
        assert_eq!(store.event_by_id(id).unwrap().unwrap().title, "Title B");

        // A sync that fetched after the save takes what the provider says.
        store.begin_sync_fetch();
        let title_c = draft("Title C", start, start + Duration::hours(1));
        store
            .upsert_google_event_from_series(calendar_id, "evt-1", None, &title_c, &[])
            .unwrap();
        assert_eq!(store.event_by_id(id).unwrap().unwrap().title, "Title C");
    }

    #[test]
    fn a_sync_that_fetched_before_an_event_was_created_does_not_prune_it() {
        let store = Store::open_in_memory().unwrap();
        let calendar_id = google_calendar(&store);
        let start = Local
            .with_ymd_and_hms(2026, 7, 20, 9, 0, 0)
            .single()
            .unwrap();

        store.begin_sync_fetch();
        let created = draft("New", start, start + Duration::hours(1));
        let id = crate::undo::cache_remote_creation(&store, calendar_id, &created, true, "evt-new")
            .unwrap();
        store
            .prune_google_events(
                calendar_id,
                &[],
                start - Duration::days(1),
                start + Duration::days(1),
            )
            .unwrap();
        assert!(store.event_by_id(id).unwrap().is_some());
    }

    #[test]
    fn caldav_account_stores_server_url_and_surfaces_it_on_events() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_caldav_account(
                "me",
                "https://caldav.fastmail.com/",
                "me (caldav.fastmail.com)",
                "caldav-password:https://caldav.fastmail.com|me",
            )
            .unwrap();

        let accounts = store.caldav_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(
            accounts[0].server_url.as_deref(),
            Some("https://caldav.fastmail.com/")
        );
        // A CalDAV account must not leak into the iCloud provider list.
        assert!(store.icloud_accounts().unwrap().is_empty());

        let calendar_id = store
            .upsert_caldav_calendar(
                account_id,
                "/dav/calendars/me/work/",
                "Work",
                "#123456",
                true,
            )
            .unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);
        store
            .upsert_caldav_event(
                calendar_id,
                "/dav/calendars/me/work/evt.ics",
                &draft("Standup", start, end),
                &[],
            )
            .unwrap();

        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].account_provider.as_deref(), Some("caldav"));
        assert_eq!(
            events[0].account_server_url.as_deref(),
            Some("https://caldav.fastmail.com/")
        );
        assert_eq!(
            events[0].icloud_event_id.as_deref(),
            Some("/dav/calendars/me/work/evt.ics")
        );
    }

    #[test]
    fn caldav_identity_is_scoped_to_server() {
        let store = Store::open_in_memory().unwrap();
        // Same username, two different servers → two distinct accounts.
        let fastmail = store
            .upsert_caldav_account(
                "me",
                "https://caldav.fastmail.com/",
                "me (fastmail)",
                "caldav-password:https://caldav.fastmail.com|me",
            )
            .unwrap();
        let nextcloud = store
            .upsert_caldav_account(
                "me",
                "https://cloud.example.com/remote.php/dav",
                "me (nextcloud)",
                "caldav-password:https://cloud.example.com/remote.php/dav|me",
            )
            .unwrap();
        assert_ne!(fastmail, nextcloud);
        assert_eq!(store.caldav_accounts().unwrap().len(), 2);

        // Reconnecting the same username+server updates in place, and can move
        // the display name without spawning a third row.
        let fastmail_again = store
            .upsert_caldav_account(
                "me",
                "https://caldav.fastmail.com/",
                "me (fastmail, renamed)",
                "caldav-password:https://caldav.fastmail.com|me",
            )
            .unwrap();
        assert_eq!(fastmail_again, fastmail);
        assert_eq!(store.caldav_accounts().unwrap().len(), 2);
    }

    #[test]
    fn google_account_identity_unaffected_by_server_url_column() {
        // Re-authing the same Google account must still update in place, not
        // create a duplicate, now that the identity index coalesces the
        // (always-NULL for Google) server_url.
        let store = Store::open_in_memory().unwrap();
        let first = store
            .upsert_google_account("person@example.com", "Person", "google:person")
            .unwrap();
        let second = store
            .upsert_google_account("person@example.com", "Person Renamed", "google:person")
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(store.google_accounts().unwrap().len(), 1);
    }

    #[test]
    fn upsert_google_event_is_scoped_to_calendar() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let work_calendar_id = store
            .upsert_google_calendar(account_id, "cal-work", "Work", "#ff0000", true)
            .unwrap();
        let home_calendar_id = store
            .upsert_google_calendar(account_id, "cal-home", "Home", "#00ff00", true)
            .unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);

        store
            .upsert_google_event(
                work_calendar_id,
                "shared-id",
                &draft("Work event", start, end),
                &[],
            )
            .unwrap();
        store
            .upsert_google_event(
                home_calendar_id,
                "shared-id",
                &draft("Home event", start, end),
                &[],
            )
            .unwrap();

        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        let titles: Vec<&str> = events.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(events.len(), 2);
        assert!(titles.contains(&"Work event"));
        assert!(titles.contains(&"Home event"));
    }

    #[test]
    fn prune_google_events_removes_only_stale_synced_ones() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);

        store
            .upsert_google_event(calendar_id, "keep", &draft("Keep", start, end), &[])
            .unwrap();
        store
            .upsert_google_event(calendar_id, "gone", &draft("Gone", start, end), &[])
            .unwrap();
        store
            .create_event(calendar_id, &draft("Local one", start, end))
            .unwrap();

        store
            .prune_google_events(
                calendar_id,
                &["keep".to_string()],
                start - Duration::minutes(1),
                end + Duration::minutes(1),
            )
            .unwrap();

        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        let titles: Vec<&str> = events.iter().map(|e| e.title.as_str()).collect();
        assert!(titles.contains(&"Keep"));
        assert!(titles.contains(&"Local one"));
        assert!(!titles.contains(&"Gone"));
    }

    #[test]
    fn prune_google_events_with_empty_keep_list_removes_all_synced_events() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account(
                "person@example.com",
                "person@example.com",
                "google-refresh-token:person@example.com",
            )
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);

        store
            .upsert_google_event(calendar_id, "gone-1", &draft("Gone 1", start, end), &[])
            .unwrap();
        store
            .upsert_google_event(calendar_id, "gone-2", &draft("Gone 2", start, end), &[])
            .unwrap();
        store
            .create_event(calendar_id, &draft("Local one", start, end))
            .unwrap();

        store
            .prune_google_events(
                calendar_id,
                &[],
                start - Duration::minutes(1),
                end + Duration::minutes(1),
            )
            .unwrap();

        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Local one");
        assert!(events[0].google_event_id.is_none());
    }

    #[test]
    fn pruning_spares_every_instance_under_a_resource_that_could_not_be_read() {
        // The sync couldn't read one instance of series.ics, so it can't say
        // which of the cached instances the server dropped — all of them stay.
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_icloud_account("person@example.com", "person@example.com", "token")
            .unwrap();
        let calendar_id = store
            .upsert_caldav_calendar(account_id, "/calendars/work/", "Work", "#ff9500", true)
            .unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);
        for id in [
            "/calendars/work/series.ics#20260709T183000Z",
            "/calendars/work/series.ics#20260716T183000Z",
            "/calendars/work/gone.ics",
        ] {
            store
                .upsert_caldav_event(calendar_id, id, &draft("Series", start, end), &[])
                .unwrap();
        }

        store
            .prune_caldav_events(
                calendar_id,
                &[],
                &["/calendars/work/series.ics".to_string()],
                start - Duration::minutes(1),
                end + Duration::minutes(1),
            )
            .unwrap();

        let mut ids = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap()
            .into_iter()
            .filter_map(|event| event.icloud_event_id)
            .collect::<Vec<_>>();
        ids.sort();
        assert_eq!(
            ids,
            vec![
                "/calendars/work/series.ics#20260709T183000Z".to_string(),
                "/calendars/work/series.ics#20260716T183000Z".to_string(),
            ],
            "the protected resource's instances stay; the absent one goes"
        );
    }

    #[test]
    fn pruning_still_removes_an_event_the_server_no_longer_lists() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_icloud_account("person@example.com", "person@example.com", "token")
            .unwrap();
        let calendar_id = store
            .upsert_caldav_calendar(account_id, "/calendars/work/", "Work", "#ff9500", true)
            .unwrap();
        let start = Local::now();
        let end = start + Duration::hours(1);
        store
            .upsert_caldav_event(
                calendar_id,
                "/calendars/work/kept.ics",
                &draft("Kept", start, end),
                &[],
            )
            .unwrap();
        store
            .upsert_caldav_event(
                calendar_id,
                "/calendars/work/gone.ics",
                &draft("Gone", start, end),
                &[],
            )
            .unwrap();

        store
            .prune_caldav_events(
                calendar_id,
                &["/calendars/work/kept.ics".to_string()],
                &[],
                start - Duration::minutes(1),
                end + Duration::minutes(1),
            )
            .unwrap();

        let events = store
            .events_between(start - Duration::minutes(1), end + Duration::minutes(1))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Kept");
    }

    #[test]
    fn pruning_a_sync_window_preserves_cached_events_outside_it() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account("person@example.com", "Person", "token")
            .unwrap();
        let calendar_id = store
            .upsert_google_calendar(account_id, "cal-abc", "Work", "#ff0000", true)
            .unwrap();
        let now = Local::now();
        let old_start = now - Duration::days(365);

        store
            .upsert_google_event(
                calendar_id,
                "old-event",
                &draft("Old", old_start, old_start + Duration::hours(1)),
                &[],
            )
            .unwrap();
        store
            .upsert_google_event(
                calendar_id,
                "stale-current-event",
                &draft("Stale", now, now + Duration::hours(1)),
                &[],
            )
            .unwrap();

        store
            .prune_google_events(
                calendar_id,
                &[],
                now - Duration::days(1),
                now + Duration::days(1),
            )
            .unwrap();

        let old_events = store
            .events_between(
                old_start - Duration::minutes(1),
                old_start + Duration::hours(2),
            )
            .unwrap();
        assert_eq!(old_events.len(), 1);
        let current_events = store
            .events_between(now - Duration::minutes(1), now + Duration::hours(2))
            .unwrap();
        assert!(current_events.is_empty());
    }

    #[test]
    fn pruning_google_calendars_removes_unsubscribed_calendars() {
        let store = Store::open_in_memory().unwrap();
        let account_id = store
            .upsert_google_account("person@example.com", "Person", "token")
            .unwrap();
        store
            .upsert_google_calendar(account_id, "keep", "Keep", "#ff0000", true)
            .unwrap();
        store
            .upsert_google_calendar(account_id, "remove", "Remove", "#00ff00", true)
            .unwrap();

        store
            .prune_google_calendars(account_id, &["keep".to_string()])
            .unwrap();

        let calendars = store.calendars_for_account(account_id).unwrap();
        assert_eq!(calendars.len(), 1);
        assert_eq!(calendars[0].google_calendar_id.as_deref(), Some("keep"));
    }
}
