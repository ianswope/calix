use super::*;

#[cfg(test)]
#[allow(deprecated)] // Exercises the same GTK dialog API as file_picker below.
pub(crate) fn import_button_opens_a_file_picker() -> bool {
    let ui = test_ui(Rc::new(Store::open_in_memory().unwrap()));
    let button = button(&ui);
    let window = adw::Window::builder().content(&button).build();
    window.present();
    button.emit_clicked();
    crate::gui_leaks::drain();
    let picker = gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::FileChooserDialog>().ok())
        .find(|picker| {
            picker.is_visible() && picker.transient_for().as_ref() == Some(window.upcast_ref())
        });
    let opened = picker.is_some();
    if let Some(picker) = picker {
        picker.response(gtk::ResponseType::Cancel);
    }
    // Reopen through the actual button and select a file. This verifies the
    // callback reaches the destination chooser, not merely that a window opens.
    if opened {
        let path =
            std::env::temp_dir().join(format!("calix-import-picker-{}.ics", std::process::id()));
        std::fs::write(&path, "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:picker-test\r\nDTSTART:20261214T150000Z\r\nDTEND:20261214T160000Z\r\nSUMMARY:Picker test\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").unwrap();
        // Production uses this overlay as the import dialog's parent.
        window.set_content(Some(&ui.toast_overlay));
        ui.toast_overlay.set_child(Some(&button));
        button.emit_clicked();
        crate::gui_leaks::drain();
        let picker = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::FileChooserDialog>().ok())
            .find(|picker| {
                picker.is_visible() && picker.transient_for().as_ref() == Some(window.upcast_ref())
            })
            .unwrap();
        let file = gio::File::for_path(&path);
        picker.set_file(&file).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while picker.file().and_then(|selected| selected.path()).as_ref() != Some(&path)
            && std::time::Instant::now() < deadline
        {
            crate::gui_leaks::drain();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            picker.file().and_then(|selected| selected.path()).as_ref(),
            Some(&path)
        );
        picker.response(gtk::ResponseType::Accept);
        while window.visible_dialog().is_none() && std::time::Instant::now() < deadline {
            crate::gui_leaks::drain();
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::remove_file(path).unwrap();
        let destination = window
            .visible_dialog()
            .expect("choosing an ICS file must open the destination picker");
        assert_eq!(destination.title(), "Import Calendar File");
        destination.force_close();
    }
    window.destroy();
    opened
}

pub(super) fn button(ui: &Rc<Ui>) -> gtk::Button {
    let button = gtk::Button::from_icon_name("document-open-symbolic");
    button.set_tooltip_text(Some("Import an ICS file"));
    button.connect_clicked(clone!(
        #[weak]
        ui,
        move |button| {
            let parent = button.root().and_downcast::<gtk::Window>();
            if crate::xdg::in_flatpak() {
                // The portal grants access to files outside Flatpak's sandbox.
                open_portal(&ui, parent.as_ref());
            } else {
                let weak = Rc::downgrade(&ui);
                let picker = file_picker(parent.as_ref(), move |file| {
                    if let Some(ui) = weak.upgrade() {
                        read_file(&ui, file);
                    }
                });
                picker.present();
            }
        }
    ));
    button
}

fn open_portal(ui: &Rc<Ui>, parent: Option<&gtk::Window>) {
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("iCalendar files (.ics)"));
    filter.add_suffix("ics");
    filter.add_mime_type("text/calendar");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    let chooser = gtk::FileDialog::builder()
        .title("Import Calendar File")
        .accept_label("Choose")
        .filters(&filters)
        .default_filter(&filter)
        .build();
    chooser.open(
        parent,
        gio::Cancellable::NONE,
        clone!(
            #[weak]
            ui,
            move |result| match result {
                Ok(file) => read_file(&ui, file),
                Err(error)
                    if error.matches(gtk::DialogError::Dismissed)
                        || error.matches(gtk::DialogError::Cancelled) => {}
                Err(error) => ui.toast(&format!("Could not open file: {error}")),
            }
        ),
    );
}

/// Use GTK's own dialog on desktop installs: a stalled desktop portal must
/// not make Import a silent no-op. GtkFileDialog always delegates to that
/// portal; the older dialog API is required to host the picker ourselves.
#[allow(deprecated)]
fn file_picker(
    parent: Option<&gtk::Window>,
    on_chosen: impl Fn(gio::File) + 'static,
) -> gtk::FileChooserDialog {
    let dialog = gtk::FileChooserDialog::new(
        Some("Choose Calendar File"),
        parent,
        gtk::FileChooserAction::Open,
        &[
            ("Cancel", gtk::ResponseType::Cancel),
            ("Choose", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_modal(true);
    dialog.set_destroy_with_parent(true);
    dialog.set_default_size(760, 520);
    dialog.set_default_response(gtk::ResponseType::Accept);
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("iCalendar files (.ics)"));
    filter.add_suffix("ics");
    filter.add_mime_type("text/calendar");
    dialog.add_filter(&filter);
    dialog.set_filter(&filter);
    dialog.connect_response(move |dialog, response| {
        let selected = if response == gtk::ResponseType::Accept {
            dialog.file()
        } else {
            None
        };
        dialog.destroy();
        if let Some(file) = selected {
            on_chosen(file);
        }
    });
    dialog
}

pub(super) fn connect_drop(window: &impl IsA<gtk::Widget>, ui: &Rc<Ui>) {
    let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    drop.connect_drop(clone!(
        #[weak]
        ui,
        #[upgrade_or]
        false,
        move |_, value, _, _| {
            let Ok(files) = value.get::<gdk::FileList>() else {
                return false;
            };
            let files = files.files();
            if files.len() != 1 {
                ui.toast("Drop one ICS file at a time");
                return false;
            }
            read_file(&ui, files[0].clone());
            true
        }
    ));
    window.add_controller(drop);
}

fn read_file(ui: &Rc<Ui>, file: gio::File) {
    let filename = file
        .basename()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Calendar file".into());
    let Some(path) = file.path() else {
        ui.toast("Save the ICS file to this computer before importing it");
        return;
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = std::fs::read_to_string(path)
            .map_err(|error| format!("Could not read the calendar file: {error}"))
            .and_then(|text| crate::ics_import::parse(&text));
        let _ = tx.send(result);
    });
    glib::timeout_add_local(
        Duration::from_millis(50),
        clone!(
            #[weak]
            ui,
            #[upgrade_or]
            glib::ControlFlow::Break,
            move || {
                match rx.try_recv() {
                    Ok(Ok(document)) => {
                        let saved_ui = Rc::downgrade(&ui);
                        let changed_ui = Rc::downgrade(&ui);
                        let dialog = crate::import_dialog::build(
                            ui.store.clone(),
                            create_targets(&ui)
                                .into_iter()
                                .map(|choice| choice.target)
                                .collect(),
                            document,
                            &filename,
                            move |saved, count| {
                                if let Some(ui) = saved_ui.upgrade() {
                                    ui.apply_saved(saved);
                                    if count > 0 {
                                        ui.toast(&format!("Imported {count} event(s)"));
                                    }
                                }
                            },
                            move |change| {
                                if let Some(ui) = changed_ui.upgrade() {
                                    ui.record(change);
                                }
                            },
                        );
                        dialog.present(Some(&ui.toast_overlay));
                    }
                    Ok(Err(error)) => ui.toast(&error),
                    Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        ui.toast("Could not read the calendar file")
                    }
                }
                glib::ControlFlow::Break
            }
        ),
    );
}
