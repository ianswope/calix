use crate::event_dialog::{self, CreateTarget, Saved};
use crate::ics_import;
use crate::store::{EventDraft, Store};
use crate::subscription::SubscribedDocument;
use crate::undo;
use adw::prelude::*;
use gtk::glib::{self, clone};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

type OnSaved = Rc<dyn Fn(Saved, usize)>;

pub(crate) fn build(
    store: Rc<Store>,
    targets: Vec<CreateTarget>,
    document: SubscribedDocument,
    filename: &str,
    on_saved: impl Fn(Saved, usize) + 'static,
    on_change: impl Fn(undo::Record) + 'static,
) -> adw::Dialog {
    let dialog = adw::Dialog::builder()
        .title("Import Calendar File")
        .content_width(560)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    for set in [
        gtk::Widget::set_margin_top,
        gtk::Widget::set_margin_bottom,
        gtk::Widget::set_margin_start,
        gtk::Widget::set_margin_end,
    ] {
        set(content.upcast_ref(), 18);
    }
    let group = adw::PreferencesGroup::builder()
        .title(filename)
        .description("Add a copy of these events to a calendar. Importing again creates another copy. Invitations will not be sent.")
        .build();
    let names: Vec<&str> = targets.iter().map(CreateTarget::name).collect();
    let selector = adw::ComboRow::builder()
        .title("Destination calendar")
        .model(&gtk::StringList::new(&names))
        .build();
    selector.set_use_subtitle(true);
    group.add(&selector);
    content.append(&group);
    let preview = gtk::Label::new(Some(
        &document
            .events
            .iter()
            .filter(|event| event.series_id.is_none())
            .take(5)
            .map(|event| {
                format!(
                    "{} — {}",
                    event.draft.start.format("%b %-d, %Y"),
                    event.draft.title
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
    ));
    preview.set_xalign(0.0);
    preview.set_wrap(true);
    content.append(&preview);
    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_wrap(true);
    content.append(&status);
    let import = gtk::Button::with_label("Import");
    import.add_css_class("suggested-action");
    import.set_halign(gtk::Align::End);
    import.set_sensitive(!targets.is_empty());
    content.append(&import);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&content));
    dialog.set_child(Some(&toolbar));

    let on_saved: OnSaved = Rc::new(on_saved);
    let on_change: Rc<dyn Fn(undo::Record)> = Rc::new(on_change);
    import.connect_clicked(clone!(
        #[weak]
        dialog,
        #[weak]
        selector,
        #[weak]
        status,
        move |button| {
            let Some(target) = targets.get(selector.selected() as usize) else {
                return;
            };
            if let CreateTarget::Unavailable { error, .. } = target {
                status.set_label(error);
                return;
            }
            if let CreateTarget::Local { calendar_id, .. } = target {
                match ics_import::save_local(&store, *calendar_id, &document) {
                    Ok(count) => {
                        on_saved(Saved::Cached, count);
                        dialog.close();
                    }
                    Err(error) => status.set_label(&error),
                }
                return;
            }
            let drafts = match ics_import::remote_drafts(&document) {
                Ok(drafts) => drafts,
                Err(error) => {
                    status.set_label(&error);
                    return;
                }
            };
            button.set_sensitive(false);
            selector.set_sensitive(false);
            dialog.set_can_close(false);
            let run = Rc::new(ImportRun {
                store: store.clone(),
                target: target.clone(),
                total: drafts.len(),
                drafts: RefCell::new(drafts.into()),
                completed: Cell::new(0),
                stale: Cell::new(false),
                dialog: dialog.clone(),
                status: status.clone(),
                on_saved: on_saved.clone(),
                on_change: on_change.clone(),
            });
            run.next();
        }
    ));
    dialog
}

/// Owns widgets only while the finite sequence of provider saves is running.
/// No widget signal captures this object, so the dialog can be freed afterwards.
struct ImportRun {
    store: Rc<Store>,
    target: CreateTarget,
    drafts: RefCell<VecDeque<EventDraft>>,
    completed: Cell<usize>,
    total: usize,
    stale: Cell<bool>,
    dialog: adw::Dialog,
    status: gtk::Label,
    on_saved: OnSaved,
    on_change: Rc<dyn Fn(undo::Record)>,
}

impl ImportRun {
    fn next(self: &Rc<Self>) {
        let Some(draft) = self.drafts.borrow_mut().pop_front() else {
            (self.on_saved)(self.saved(), self.completed.get());
            self.dialog.set_can_close(true);
            self.dialog.close();
            return;
        };
        self.status.set_label(&format!(
            "Importing event {} of {}…",
            self.completed.get() + 1,
            self.total
        ));
        let run = self.clone();
        event_dialog::create_event_async(
            self.store.clone(),
            self.target.clone(),
            draft,
            self.on_change.clone(),
            move |result| match result {
                Ok(saved) => {
                    run.completed.set(run.completed.get() + 1);
                    if saved == Saved::StaleUntilSync {
                        run.stale.set(true);
                    }
                    run.next();
                }
                Err((error, retryable)) => {
                    if !retryable {
                        run.stale.set(true);
                    }
                    run.status.set_label(&format!(
                        "Import stopped after {} of {} events. {error}",
                        run.completed.get(),
                        run.total
                    ));
                    run.dialog.set_can_close(true);
                    (run.on_saved)(run.saved(), run.completed.get());
                }
            },
        );
    }

    fn saved(&self) -> Saved {
        if self.stale.get() {
            Saved::StaleUntilSync
        } else {
            Saved::Cached
        }
    }
}
