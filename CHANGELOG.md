# Changelog

## 0.13.0 — 2026-12-29

An .ics file can be imported into a calendar you choose, including one on
Google, iCloud or CalDAV. The sidebar no longer keeps a mini month. Opening
the laptop no longer stacks a failed-sync message for every account.

### Added

- An Import button in the header, or dropping a .ics file on the window, opens a picker for the destination calendar. The whole file is checked before anything is saved; unreadable events and unsupported recurrence rules are reported up front.
- Local, Google, iCloud and other CalDAV calendars accept imports. Recurring events with moved or excluded occurrences still need a local calendar. An online import that stops partway reports how many events were saved.
- Calendar names in pickers and the event popover show their provider and account, so two calendars called "Family" can be told apart. Subscription URLs are never shown, since they can carry private tokens.

### Changed

- The sidebar no longer shows a mini month. It took a fixed block of the sidebar and did not scroll away with the account list. The year view still jumps to a date.

### Fixed

- Opening the laptop no longer stacks a "failed to sync" message for every account. Those were automatic syncs that ran before the network was back, and each one carried an Accounts button, so it looked as if every account had to be added again. Calix waits for the network, retries quietly for a little while, and only stays on screen when a sign-in or password actually needs updating. Accounts says "Couldn't reach the server. Calix will try again."
- A save made while a sync is downloading is no longer overwritten, and an event created in that window is no longer pruned. New occurrences of a series keep a reminder after the series master has been pruned.
- A stale undo or redo drops the change it started on, not one recorded while it was out. A drag or cut waits while an undo or redo is still on the provider.
- Moving all events of a CalDAV series moves each changed occurrence's times with it. A Google series move carries the rule's end and excluded dates, and is refused when the series has changed or deleted instances a master update would leave on the old times.
- The shared HTTP client refuses a redirect from HTTPS to plain HTTP, and sends no Referer. Updating the password of an HTTP CalDAV account keeps HTTP allowed.
- The login entry quotes the program path, and a path with a line break is refused.
- The empty part of overlapping events selects the hour under it and creates an event on double-click. The all-day end field names the last day. Grid shortcuts are ignored while a popover has focus.
- The import button opens Calix's own file chooser, because the desktop portal chooser failed without showing a window.

## 0.12.0 — 2026-12-07

Calix gets ready for Flathub. Its app ID is now `com.smallswope.Calix`, and
saved sign-ins, calendars, settings and the login entry all carry over. The
Flatpak build follows the Omarchy theme and terminal font.

### Changed

- Calix's app ID is now `com.smallswope.Calix`, from `com.ianswope.Calix`, so it can be published on Flathub under a domain its developer controls. Saved sign-ins, calendars and settings carry over. A "start Calix when you sign in" entry is moved to the new name on first launch, and the install scripts remove the launcher, icon and metadata files left under the old name.

### Fixed

- The Flatpak build follows the Omarchy theme and the Alacritty font. Inside the sandbox Calix looked for them under its own private directories, found nothing, and fell back to stock colors.

## 0.11.0 — 2026-12-07

Each account in the sidebar folds away, and the list keeps its place when a
calendar is shown or hidden. Clickable things show the hand pointer. On
Kanagawa, busy days and the Edit button are readable again, and a mistyped
Google OAuth client can be corrected from the app.

### Added

- Each account in the sidebar's calendar list folds away. Its calendars sit under a row with the account's name and how many calendars it has, and the row stays folded or open through syncs and restarts. The local calendars fold the same way.
- Buttons, switches, checkboxes and rows you can click show the hand pointer, as other Omarchy apps do. That includes the buttons libadwaita draws in dialogs, toasts and the header bar. A disabled button keeps the arrow, and event blocks keep their grab cursor.
- A saved Google OAuth client can be corrected from the app. **Connect an account** lists **Google OAuth client** once one is saved, and a sign-in that fails because of the client offers **Edit client** on its message. Before, a mistyped client ID or secret could only be fixed in `config.toml`.

### Changed

- When Google turns down the client ID or secret, Calix says that the client is the problem, instead of reporting a rejected request. A sign-in that times out mentions that a wrong client ID can cause it, since Google then shows its own error page and never returns to Calix.

### Fixed

- The Edit button in an event's popover is readable again. Its label took the event title's color, so on Kanagawa, where the accent is the text color, it vanished into its own fill, and on other themes it was dark text on the accent. The title's color rule now stops at the event block.
- Busy days in the year view and the sidebar month, and other accent-colored text, read on the theme's background again. Calix left that text color for libadwaita to work out, so a user `gtk.css` or a `GTK_THEME` setting could replace it, and on Kanagawa it came out black on a near-black sidebar. Calix now sets the accent, destructive, success and warning text colors itself, and darkens or lightens any that would fall below 4.5:1 on the background.
- The sidebar's calendar list keeps its place when a calendar is shown or hidden, and when a sync refreshes the list. It used to jump back to the top. Keyboard focus stays on the calendar it was on.

## 0.10.0 — 2026-11-13

Calix recolors when you switch Omarchy themes, and times follow the system's
12-hour or 24-hour clock. Most of this release fixes CalDAV sync, repeating
events and undo: moving a series keeps its exceptions, a sync that cannot
read every collection no longer drops calendars, and new repeats hold their
time across daylight saving changes.

### Added

- Calix recolors when you switch Omarchy themes. It used to keep the palette it started with until it was restarted.

### Changed

- The Homebrew formula installs the tagged release. `--HEAD` still builds master.
- Times follow the locale's clock. The week grid, event times, the drag preview, notifications, and an account's last update use 12-hour or 24-hour time with the system.

### Fixed

- Week and day view no longer flash the period you just left when a swipe lands. Moving the offscreen page across clamped the carousel back onto that period for a frame, after the title had already changed. The position is corrected before that frame paints. A sync landing on the week or day you are looking at also no longer rebuilds that page out from under you.
- A subscribed repeat with an excluded or moved day is kept as a series, so that day stays right past the old sync window. A repeat Calix cannot read, such as a holiday file that names months, stays its first date and the sync is marked incomplete.
- A CalDAV collection that could not be read no longer takes the cached calendars beneath it with it. A discovery that finds no calendars at all prunes nothing, since it is far more likely a proxy page than an emptied account.
- Editing or deleting one occurrence of a CalDAV series finds the override already stored for it, even when the server names that occurrence in UTC and the client in the series' zone. The edited occurrence keeps the guests and alarms of its series.
- Moving all events of a series moves its excluded dates, its end date and its changed occurrences with it. Before, the deleted dates came back and the last occurrence could drop off.
- A new repeating timed event is anchored to the local time zone, so it keeps its wall-clock time across daylight saving changes.
- A time in the hour the clocks skip or repeat is read as a real time, and an event opened and saved untouched keeps the instant it had.
- Undo follows an event that was deleted and put back under a new id, and a change made while an undo or redo waits on the provider is no longer the one it commits.
- Dragging a multi-day event by a later day's chip moves it by the distance dragged, not from that day.
- A theme whose `colors.toml` lists both the named hues and the ANSI slots themes Calix again, instead of leaving it on the last palette that parsed.
- Only a location you are typing is sent to the geocoder. Locations filled in from a saved event, and links, never leave the machine.
- A subscribed feed over the size limit is refused before it is read in full, a feed that opens with a byte order mark is read, and a duration too long to be an event is marked unreadable instead of crashing the sync.
- A server URL with a password in it is refused, since it would be stored and shown outside the keyring.
- A database that is locked or damaged is reported as a failure, not as Calix never having been set up.
- A command-line argument that is not valid Unicode no longer stops Calix from starting.
- Uninstalling removes the login entry that background alerts write.

## 0.9.0 — 2026-10-26

A public calendar link can be subscribed read-only, and an event can repeat
on a custom schedule or carry more than one reminder. Dates follow the system
locale, including when an account was last updated. One occurrence of a
repeating event can be changed on its own, and undo can put a synced series
back, including the provider's per-occurrence overrides.

### Added

- A public .ics or webcal link can be subscribed as a read-only calendar. Events refresh with the other accounts, and Calix will not edit them.
- Events can repeat on a custom interval, on chosen weekdays, for a set number of times, or until a date.
- Events can have several reminders, selected individually in the event dialog.
- Weekday and month names follow the system locale.
- Google recurring events offer This event and All events for edits and deletes.
- Undo can recreate deleted events on synced calendars and retain their new provider identities.
- Undo covers an all-events edit or delete, and creating a repeating event on a synced calendar. Taking one back puts the provider's series back, including per-occurrence overrides.
- One occurrence of a local repeating event can be edited, moved, or deleted on its own. The rest of the series stays as it is, and undo puts that one date back.

### Changed

- Weeks begin on the system locale's first weekday.
- Event notes use a multiline editor.
- Calendar screenshots include month, week and year views.

### Fixed

- Starting Calix at login works under Flatpak. The switch asks the system background portal, which writes the login entry on the host, instead of a file inside the sandbox that the session never reads.
- Day titles, week ranges, notification dates, year-view tooltips, and event dates follow the locale's names and day-month order.
- The accounts list writes a calendar's last update with the locale's month name and day-month order. The clock stays in 12-hour form.
- Connecting a Nextcloud account no longer fails calendar discovery when the server's trashbin collection answers 501. Calendars listed beside an unreadable collection stay available.
- Primary and destructive buttons keep readable fills on light accents.
- Accent text uses the higher-contrast choice of black or white.
- The sidebar mini month no longer repeats its month title.

### Security

- Updated rustls to 0.23.46 for GHSA-2mjx-qc3c-rqvc.

## 0.8.0 — 2026-10-21

Events follow the pointer when you drag them: into the next day, up into the
all-day band, or down onto a time, and moving a repeating event shifts the
whole series after you confirm. The week and day grid keeps the hours you
scrolled to through a sync, a resize, and a step to the next week. A standing
sync failure is announced once, with a button that opens Accounts.

### Added

- Web addresses in an event's location and notes open in the browser, and a
  recognized meeting link gets a **Join meeting** button.
- Mouse-wheel scrolling of the week and day grid is eased over a few frames
  instead of jumping a step per detent. The distance per detent is GTK's own,
  so the wheel covers the same ground as before; touchpad scrolling, Shift+wheel
  paging, and a grid that already fits the window are untouched.

### Changed

- A sync that fails on a timer says so once. The quarter-hourly pass used to
  toast the same failure every time it ran — an expired Google sign-in was
  announced ninety-six times a day until it was renewed. It is now announced
  when it first appears and again only if it changes or clears and returns; a
  manual refresh still always reports. A failure only you can put right — a
  sign-in to renew, a password to update — stays on screen until dismissed and
  carries an **Accounts** button that opens the dialog with **Update sign-in**
  on it, instead of fading after five seconds while nobody was looking.
- The Google setup instructions now say to publish the OAuth app to Production
  from the start. Leaving it in Testing, which the README used to call fine, is
  what makes Google expire the sign-in every seven days.
- Dragging an event follows the pointer. The day under the cursor is the one
  that changes, so a wide block crosses into the next day and a day page can
  move sideways. Dragging above the hours makes the event all-day, and dropping
  an all-day event on a time makes a one-hour event. Moving a repeating event
  shifts the whole series from the occurrence you grabbed, after you confirm.
- A sync that finds nothing new no longer rewrites the calendars or redraws the
  window. The writes for one account land in a single transaction.

### Fixed

- Launching Calix while it is already running in the background no longer
  leaves a second, windowless `calix` process behind. The launcher forwarded
  its command line to the running instance and presented the window, but then
  never exited: the hold that keeps the background process alive was taken
  before the process knew whether it was the running instance or a messenger
  to it, and GApplication's main loop runs for as long as anything holds it.
  Only the running instance takes the hold now.
- Week and day view no longer snap back to the bottom of the day when the
  window is resized. From early afternoon on, the hour a page opens at — two
  hours before now — can't reach the top of the viewport, and the handler
  placing it kept watching for a range that would never come, re-placing and
  so re-clamping to the bottom on every later change to the grid's range. On a
  tiling desktop that is every window opened or closed beside Calix. The page
  now opens as far toward its hour as it can go and is then left alone. The
  opening position is also set before the grid is first laid out, so the first
  painted frame is already at the right hour rather than placed during it.
- A sync landing, a save, a drag, an undo, or a calendar toggled in the
  sidebar no longer throws the view back to "now". Every rebuild re-landed on
  the page's opening position, so an evening scrolled to was lost whenever the
  quarter-hourly sync finished, and an event dragged to 7 PM could scroll out
  of view the moment it was dropped. Rebuilds the user didn't navigate to keep
  the hours on screen; Today, a picked date, and a change of view still land
  where they always did.
- Swiping or stepping to the next week shows it at the same hours. The
  neighbouring pages opened at "now" or 8 AM regardless of where the visible
  page had been scrolled, so the hour axis jumped with every change of period.
  The three pages now scroll together, and a page built to replace one keeps
  the hours on screen.
- Pressing an arrow twice quickly moves two periods. A press during the step
  animation was swallowed, because the carousel was already heading for that
  page, and a press in the frames after it landed rebuilt all three pages under
  the user's eyes. Presses that arrive while a step is in flight are queued and
  applied once it lands; a run of them jumps in one rebuild.
- A backward swipe recycles its far page at once instead of after a 180 ms
  wait. libadwaita emits `page-changed` only once the scroll animation has
  finished, so there was no animation to wait out — only a window in which the
  carousel wasn't trusted and a second swipe or press was ignored.
- Opening an event from search lands the week or day grid an hour above the
  event instead of at "now".
- A repeating all-day event stays on its own calendar days across a
  daylight-saving change, instead of spilling into the next day.
- Reading a CalDAV invitation keeps a quoted attendee name, and unfolding a
  wrapped line no longer drops the character after the fold.
- An event whose notes are a long invitation, or carry an unbroken URL, can be
  opened. The inspector wraps a word that will not fit and scrolls notes that
  are taller than the window, so the popover and its Edit button stay on screen.
- Closing the window while the first sync is still running no longer crashes by
  cancelling a timer that has already finished.

## 0.7.0 — 2026-09-08

Events can be copied onto another day, changes taken back with Ctrl+Z, and
locations completed while they're typed. Seven CalDAV sync bugs are fixed, and
the calendar stops leaking the widgets it builds.

### Added

- Copy, cut and paste events. **Ctrl+C** copies the selected event and
  **Ctrl+X** cuts it (**Copy** in the event popover does the same); **Ctrl+V**
  pastes onto the selected slot, and **Paste Event** in the right-click menu
  pastes where you clicked. Pasting onto an hour in week or day view puts the
  event at that hour; pasting onto a month cell keeps its own time of day. The
  copy goes back to the calendar it came from — pushed to Google/iCloud/CalDAV
  when that calendar is synced — and every part of it can be taken back with
  Ctrl+Z. A repeat rule and a guest list are left behind, so a paste is one
  ordinary event rather than a second series or an unsent invitation, and
  cutting a repeating event is refused rather than guessed at.
- A visible selection. Clicking an event rings it; clicking empty calendar
  space highlights that slot — the day in month view, the hour in week or day
  view — and that highlight is where Ctrl+V will paste. **Esc** clears both and
  leaves the clipboard alone. Both survive the redraws that follow a sync or an
  edit.
- Location suggestions while typing. The **Location** field offers places this
  calendar has already used, then addresses from the Photon geocoder
  (OpenStreetMap data, no API key). Arrow keys and Enter pick one. Only the
  typed prefix leaves the machine, and only after a pause in typing;
  `[places] enabled = false` in `config.toml` turns that half off and leaves the
  local suggestions working offline, while `[places] endpoint` points it at a
  self-hosted geocoder instead.
- Undo and redo. **Ctrl+Z** takes back creating, editing, moving, resizing or
  deleting an event; **Ctrl+Shift+Z** (or Ctrl+Y) puts it back. Changes on
  synced calendars are undone on the provider too, so the next sync doesn't
  quietly reverse them.
- An undo only applies while the event still holds what the change wrote. If
  something else has edited it since — including a sync, or an invitation
  response arriving — Calix says so and leaves the newer version alone.
- Two command lines for reading the calendar from something else:
  `calix --agenda [FROM [THROUGH]]` prints the appointments in a range as JSON,
  and `calix --calendars` prints the calendars currently shown. Both answer
  before the window is touched, so neither opens one or keeps the app alive,
  and both read the database read-only so a running Calix is undisturbed. Meant
  for a status-bar widget on a refresh timer; see the README for the row shape
  and the error codes.

### Changed

- A single click on empty calendar space now selects that slot instead of
  opening the new-event dialog; **double-click** creates. A calendar with no
  way to point at an empty day has nowhere for a paste to land, and every other
  way of creating an event — double-click, drag across the grid, the right-click
  menu, the **+** button, Ctrl+N — is unchanged.

### Fixed

- The previous/next arrows and Ctrl+← / Ctrl+→ no longer flash the wrong
  period on the way. They rebuilt all three carousel pages, destroying and
  re-creating the very page being looked at, while a swipe of the same distance
  reused it. They now animate onto the neighbouring page the carousel is
  already holding, exactly as a swipe does, and fall back to the rebuild only
  when there is no trustworthy page to move onto.
- Week and day view no longer flick through midnight on the way to the hour
  they open at. The scroll position was applied from an idle callback, which
  runs at a lower priority than GTK's redraw, so the grid was painted at the
  top of the day and only then jumped. An idle that ran before the grid was
  measured did nothing at all, leaving that page at midnight for good.
- Closing and reopening the window while background alerts hold the process no
  longer starts a second set of alert, sync and logind loops on top of the ones
  already running.
- A failed alert query no longer advances the checkpoint past the events it
  never managed to read, which silently skipped their alerts.
- Answering a Google invitation tells the other guests, instead of changing the
  reply where only the organiser would ever see it.
- CalDAV events the server has cancelled are skipped rather than cached as
  ordinary appointments.
- A sync no longer overwrites a local edit that hasn't been pushed yet.
- A calendar's show/hide switch goes back to where it was when the store
  refuses the change, rather than showing a state that was never saved.
- An alert set on a recurring event is carried onto the occurrences a sync
  expands, so it survives the first sync after it was set.
- Replying to an iCloud or CalDAV invitation no longer corrupts the event on
  the server. The reply was being spliced into the guest's address instead of
  replacing their response, so Accept, Maybe and Decline sent back an invalid
  guest line.
- CalDAV servers that write their XML with an unexpected namespace prefix are
  read correctly. Their responses used to be missed entirely, which made a sync
  treat every cached event — and every calendar — as deleted on the server.
- Editing a synced event that was created with a duration rather than an end
  time now writes a valid event; it used to carry both.
- Editing a repeating CalDAV event that the server handed back unexpanded is
  refused with an explanation, instead of silently re-anchoring the whole
  series on the occurrence that was clicked and dropping its time zone.
- **All events** edits that move a series across a daylight-saving change land
  where they were dragged: an all-day series moves a whole day rather than
  none, and a timed series keeps its hour rather than shifting by one.
- A CalDAV event at a time the clocks skipped (2:30 AM on a spring-forward day)
  is placed an hour later, the way the iCalendar standard and Apple Calendar
  place it, instead of being left out of the sync.
- Calendar and event names carrying `&`, `<` or an apostrophe as an XML entity
  decode correctly, numeric entities included.
- Memory no longer grows for as long as Calix is open. Every calendar page,
  event popover, search popover and event dialog held a reference to itself
  from one of its own handlers, so nothing built for the grid was ever freed —
  and the grid is rebuilt after every sync, edit and navigation. Pinch-zoom was
  the worst case, leaking a full day grid per frame. The window's own state
  went the same way, which in background mode left a closed window's sync,
  alert and clock timers running for the life of the process.
- A Google sign-in can no longer be left unfinishable by a browser that opens
  a connection to the sign-in listener and sends nothing.
- Connecting a Google account no longer overwrites a `config.toml` that Calix
  couldn't parse. It reports the problem instead, leaving whatever else the
  file holds intact.

### Known gaps

- An event deleted from a synced calendar can't be restored yet; Calix says so
  rather than putting back a local row the next sync would delete again.
- Whole-series operations ("All events", and creating a repeating event) are not
  recorded, since reversing one means rewriting the provider's recurrence rule.

## 0.6.0 — 2026-08-21

Calix can now answer invitations, invite people to new Google events,
and keep syncing and alerting after its window closes.

### Added

- Invitations identified as belonging to the connected account can be accepted,
  declined, or marked tentative from the event popover. Responses are written
  back to Google Calendar and to CalDAV resources that expose a matching attendee.
- New Google events can invite email addresses and ask Google to send updates.
- Calix can start in the background at login so automatic sync and local event
  alerts continue after its window closes. The option lives in the account center.

## 0.5.1 — 2026-08-20

A fix release. In 0.5.0, Calix stopped syncing online accounts after the
first launch; anyone running 0.5.0 should update.

### Fixed

- Online accounts sync again. In 0.5.0 the sync at launch, the periodic
  background sync, the sync after waking from suspend, and the refresh after
  editing a repeating remote event all stopped running once an account was
  connected, and the account controls in the sidebar stopped responding.
- **Update sign-in** for Google now reports a mismatch instead of quietly
  connecting a second account when a different Google account signs in.
- Starting a Google sign-in while one is already open in the browser is
  refused rather than opening a second one.
- The account list no longer describes an unreadable last-sync time as a
  successful automatic sync.
- Messages that still pointed at the removed per-provider Add buttons now
  name the single **Connect an account** action.

### Security

- The database's write-ahead log and shared-memory files are created with
  owner-only permissions. In 0.5.0 only the database file itself was
  restricted, leaving cached event data readable by other local accounts.

## 0.5.0 — 2026-08-20

Calix 0.5.0 makes installation and account setup substantially easier for
people who do not want to manage developer tooling or calendar protocols.

### Added

- A first-run welcome flow with one **Connect an account** entry point.
- Friendly setup choices for Google Calendar, Apple iCloud, Fastmail,
  Nextcloud, and other calendar servers.
- In-app Google OAuth client setup with secure owner-only configuration files.
- An account center with persistent last-sync time, failure state, retry,
  credential updates, and disconnect actions.
- A graphical database recovery screen with retry, data-location, and
  diagnostic-copy actions.
- Automated release archive installation and removal checks in CI.
- A matching uninstaller inside release archives.

### Changed

- Automatic sync is emphasized instead of separate provider-specific sync
  controls.
- Known providers request only the information users need to supply; Fastmail
  no longer exposes its server URL or insecure HTTP settings.
- Account, provider, recovery, and privacy language is clearer throughout the
  application and documentation.
- Release archives use an absolute desktop-launch path and preserve user data
  explicitly during upgrades and removal.
- Homebrew, AUR, Flatpak, and runtime-prerequisite documentation is more
  accurate about current support and dependencies.

### Security and reliability

- Calix enforces owner-only permissions on its data directory, SQLite
  database, and saved Google configuration.
- Malformed configuration and database startup failures now produce
  actionable graphical diagnostics instead of silent fallback or termination.
- Packaging validation checks desktop metadata, AppStream metadata, installed
  assets, binary version output, and complete uninstall symmetry.
