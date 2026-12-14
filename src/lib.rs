//! Calix, split into a backend that knows about calendars and a frontend that
//! knows about widgets.
//!
//! Everything above the `gui` feature gate compiles without GTK: storage,
//! recurrence expansion, CalDAV and Google sync, alert scheduling, date math.
//! That isn't incidental tidiness — it's what lets the bulk of the suite run
//! headless, and it's the seam a second frontend would attach to. `cargo check
//! --no-default-features` is the thing that keeps the claim honest; if a `use
//! gtk::` ever drifts down here, that build is what fails.
//!
//! The GTK frontend lives behind `gui` (on by default) and is what the `calix`
//! binary runs.

pub mod agenda;
pub mod autostart;
pub mod build_info;
pub mod caldav;
pub mod config;
pub mod date_util;
pub mod google;
pub mod http;
pub mod icloud;
pub mod ics_import;
pub mod notify;
pub mod omarchy;
pub mod places;
pub mod provider;
pub mod recurrence;
pub mod store;
pub mod subscription;
pub mod sync;
pub mod undo;
pub mod xdg;

#[cfg(feature = "gui")]
mod calendar_dialog;
#[cfg(feature = "gui")]
mod event_dialog;
#[cfg(feature = "gui")]
mod event_popover;
#[cfg(feature = "gui")]
mod import_dialog;
#[cfg(feature = "gui")]
mod locale;
#[cfg(feature = "gui")]
mod location_completion;
#[cfg(feature = "gui")]
mod pointer;
#[cfg(feature = "gui")]
mod recurrence_picker;
#[cfg(feature = "gui")]
mod search;
#[cfg(feature = "gui")]
mod style;
#[cfg(feature = "gui")]
mod views;
#[cfg(feature = "gui")]
mod window;

#[cfg(all(test, feature = "gui"))]
mod gui_leaks;

/// The command line as text. An argument that is not valid Unicode — a file
/// path from a launcher, say — is kept with the bad bytes replaced, where
/// `std::env::args` would panic before anything had started.
#[cfg(feature = "gui")]
fn lossy_args(args: impl Iterator<Item = std::ffi::OsString>) -> Vec<String> {
    args.map(|arg| arg.to_string_lossy().into_owned()).collect()
}

/// Runs the GTK application, argv handling and all.
#[cfg(feature = "gui")]
pub fn run() -> gtk::glib::ExitCode {
    use adw::prelude::*;
    use gtk::gio;
    use gtk::glib;

    const APP_ID: &str = "com.smallswope.Calix";

    // Handled before GTK sees argv: the installed binary is a copy, so knowing
    // which commit it came from is the only way to tell a stale install from a
    // real bug. `scripts/check-installed.sh` reads this.
    let args = lossy_args(std::env::args_os());
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("calix {}", build_info::stamp());
        return glib::ExitCode::SUCCESS;
    }

    // Whether the desktop theme was picked up is invisible from a screenshot
    // once it's wrong — a missing palette and a palette that parsed to stock
    // colors look identical. This prints what was actually resolved, without
    // needing a display.
    if args.iter().any(|arg| arg == "--print-theme") {
        match omarchy::theme_overrides() {
            Some(overrides) => {
                println!("# resolved Omarchy theme (dark = {})", overrides.dark);
                print!("{}", overrides.css);
            }
            None => println!("# no Omarchy theme found; using stock Adwaita colors"),
        }
        return glib::ExitCode::SUCCESS;
    }

    // Both agenda command lines are answered here, before GTK: they exist for
    // a status-bar widget to read on a timer, and reading the day's meetings
    // must never be the thing that opens a window or holds the app alive.
    if let Some(code) = agenda::handle_cli(&args) {
        return match code {
            0 => glib::ExitCode::SUCCESS,
            _ => glib::ExitCode::FAILURE,
        };
    }

    // Same line into the journal, so a bug report from a running instance
    // carries its provenance without anyone having to think of it.
    eprintln!("calix {}", build_info::stamp());

    // Checked here, in the process the user typed into, so a bad date prints
    // where they can see it. Once forwarded, stderr belongs to whichever
    // instance started first and the complaint would land in its journal.
    if let Err(message) = date_util::parse_date_arg(&args) {
        eprintln!("calix: {message}");
        return glib::ExitCode::FAILURE;
    }

    // HANDLES_COMMAND_LINE so `calix 2026-08-22` reaches the instance that is
    // already running: GApplication forwards argv to it, and the date moves
    // the window that's up rather than opening a second one beside it.
    let non_unique = std::env::var_os("CALIX_NON_UNIQUE").is_some();
    // A clean-profile UX or integration test must be able to coexist with a
    // normally running Calix while still using the real desktop/keyring bus.
    // This opt-in is intentionally environment-only and never affects an
    // ordinary launch from the application menu.
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(application_flags(non_unique))
        .build();
    // Calix doubles as the lightweight alert process, but only when it was
    // asked to: a login launch, or the autostart option being on, keeps sync
    // and reminder timers alive after the window closes. An ordinary launch
    // still exits with its window, and `app.quit` ends either one.
    //
    // The hold is taken from `startup`, which only the primary instance emits.
    // Taken before `run`, it applied to a remote instance too — a second
    // `calix` forwarding its command line to the one already running — and
    // GApplication's main loop runs for as long as anything holds it, remote
    // or not. With autostart on, every launch from the menu presented the
    // window and then sat there as a second process for good.
    autostart::migrate_legacy_entry();
    let keeps_running = autostart::keeps_running_without_a_window(&args, autostart::enabled());
    app.connect_startup(move |app| {
        if keeps_running {
            // For the life of the process: `app.quit` ends it, hold or no hold.
            std::mem::forget(app.hold());
        }
        style::load();
        pointer::install();
        // After GTK's setlocale.
        if let Some(day) = locale::first_weekday() {
            date_util::set_first_weekday(day);
        }
        let quit = gio::SimpleAction::new("quit", None);
        let app_for_quit = app.clone();
        quit.connect_activate(move |_, _| app_for_quit.quit());
        app.add_action(&quit);
        app.set_accels_for_action("app.quit", &["<Control>q"]);
    });
    if non_unique {
        app.connect_activate(|app| window::open(app, None));
    }
    app.connect_command_line(|app, command_line| {
        let args: Vec<String> = command_line
            .arguments()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let background = autostart::is_background_launch(&args);
        // The invoking process rejects a bad date before it forwards, so one
        // can't arrive here; opening on today beats refusing to open at all.
        // Do not key this off `active_window()`: hide-on-close leaves the
        // window present but not active, and a second `--background` must
        // reuse that Ui rather than present it (or build another).
        if command_line_presents_window(background) {
            window::open(app, date_util::parse_date_arg(&args).unwrap_or(None));
        } else {
            window::start_background(app);
        }
        glib::ExitCode::SUCCESS
    });
    app.run()
}

#[cfg(feature = "gui")]
fn application_flags(non_unique: bool) -> gtk::gio::ApplicationFlags {
    let mut flags = gtk::gio::ApplicationFlags::HANDLES_COMMAND_LINE;
    if non_unique {
        flags |= gtk::gio::ApplicationFlags::NON_UNIQUE;
    }
    flags
}

/// A `--background` command line attaches to the running process without
/// presenting a window. Any other command line opens or re-presents the UI.
#[cfg(feature = "gui")]
fn command_line_presents_window(background_launch: bool) -> bool {
    !background_launch
}

#[cfg(all(test, feature = "gui"))]
mod tests {
    #[test]
    fn isolated_launches_still_handle_dates_as_command_line_arguments() {
        use gtk::gio::ApplicationFlags;

        for non_unique in [false, true] {
            let flags = super::application_flags(non_unique);
            assert!(flags.contains(ApplicationFlags::HANDLES_COMMAND_LINE));
            assert_eq!(flags.contains(ApplicationFlags::NON_UNIQUE), non_unique);
        }
    }

    #[test]
    fn a_background_command_line_does_not_present_a_window() {
        assert!(!super::command_line_presents_window(true));
        assert!(super::command_line_presents_window(false));
    }

    #[cfg(unix)]
    #[test]
    fn an_argument_that_is_not_unicode_does_not_stop_the_launch() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let args = vec![
            OsString::from("calix"),
            OsString::from_vec(vec![b'f', 0xff, b'o']),
            OsString::from("--version"),
        ];

        let args = super::lossy_args(args.into_iter());

        assert_eq!(args.len(), 3);
        assert_eq!(args[2], "--version");
    }
}
