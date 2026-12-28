//! The main screen: every note, most recently changed first.

use crate::settings::COLOR_SCHEMES;
use crate::store::{Note, Store};
use adw::prelude::*;
use gtk::{gio, glib};
use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct NoteList {
    pub page: adw::NavigationPage,
    pub rows: gtk::ListBox,
    stack: gtk::Stack,
    store: Store,
    /// The notes in the list, with their dates as shown.
    notes: RefCell<Vec<(Rc<Note>, String)>>,
    on_open: Box<dyn Fn(&Note)>,
    on_delete: Box<dyn Fn(&Note)>,
    on_error: Box<dyn Fn(&str)>,
}

impl NoteList {
    pub fn new(
        store: Store,
        on_open: impl Fn(&Note) + 'static,
        on_delete: impl Fn(&Note) + 'static,
        on_error: impl Fn(&str) + 'static,
    ) -> Rc<Self> {
        let rows = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .valign(gtk::Align::Start)
            .build();
        rows.add_css_class("boxed-list");
        rows.add_css_class("notes-list");
        let logo = gtk::Image::builder()
            .icon_name(crate::APP_ID)
            .pixel_size(96)
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build();
        let welcome = gtk::Label::builder().label("Welcome back.").margin_bottom(24).build();
        welcome.add_css_class("title-1");
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(12)
            .margin_end(12)
            .build();
        content.append(&logo);
        content.append(&welcome);
        content.append(&rows);
        let clamp = adw::Clamp::builder().maximum_size(640).child(&content).build();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&clamp)
            .build();

        let create = gtk::Button::builder()
            .label("New Note")
            .halign(gtk::Align::Center)
            .action_name("win.new")
            .build();
        create.add_css_class("pill");
        create.add_css_class("suggested-action");
        let empty = adw::StatusPage::builder()
            .icon_name("document-edit-symbolic")
            .title("No Notes")
            .description("Notes you write will appear here")
            .child(&create)
            .build();

        let stack = gtk::Stack::new();
        stack.add_named(&scroller, Some("notes"));
        stack.add_named(&empty, Some("empty"));

        let add = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("New Note (Ctrl+N)")
            .action_name("win.new")
            .build();
        let header = adw::HeaderBar::new();
        header.pack_start(&add);
        let folder = gtk::Button::builder()
            .icon_name("folder-symbolic")
            .tooltip_text("Open Notes Folder")
            .action_name("win.open-folder")
            .build();
        folder.update_property(&[gtk::accessible::Property::Label("Open Notes Folder")]);
        header.pack_end(&folder);
        header.pack_end(&color_scheme_button());
        let layout = adw::ToolbarView::builder().content(&stack).build();
        layout.add_top_bar(&header);
        let page = adw::NavigationPage::builder().title("Notebook").tag("list").child(&layout).build();

        let list = Rc::new(Self {
            page,
            rows,
            stack,
            store,
            notes: RefCell::default(),
            on_open: Box::new(on_open),
            on_delete: Box::new(on_delete),
            on_error: Box::new(on_error),
        });
        let this = Rc::downgrade(&list);
        list.rows.connect_row_activated(move |_, row| {
            let Some(list) = this.upgrade() else { return };
            let note = list.notes.borrow().get(row.index() as usize).cloned();
            if let Some((note, _)) = note {
                (list.on_open)(&note);
            }
        });
        list
    }

    pub fn find(&self, name: &str) -> Option<PathBuf> {
        self.store.find(name)
    }

    pub fn folder(&self) -> io::Result<&Path> {
        self.store.folder()
    }

    pub fn refresh(self: &Rc<Self>) {
        let notes = match self.store.list() {
            Ok(notes) => notes,
            Err(e) => return (self.on_error)(&format!("Couldn’t read notes: {e}")),
        };
        let twelve_hour = uses_twelve_hour_clock();
        let dated = |note: Note| {
            let date = date(note.modified, twelve_hour);
            (Rc::new(note), date)
        };
        let notes: Vec<_> = notes.into_iter().map(dated).collect();
        self.stack.set_visible_child_name(if notes.is_empty() { "empty" } else { "notes" });
        if *self.notes.borrow() == notes {
            return;
        }
        self.rows.remove_all();
        for (note, date) in &notes {
            self.rows.append(&self.row(note, date));
        }
        self.notes.replace(notes);
    }

    fn row(self: &Rc<Self>, note: &Rc<Note>, date: &str) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .title_lines(1)
            .subtitle_lines(1)
            .activatable(true)
            .build();
        // Only after markup is off, or titles with "&" would be misread.
        row.set_title(&note.title);
        row.set_subtitle(&note.preview);
        let date = gtk::Label::new(Some(date));
        date.add_css_class("dimmed");
        date.add_css_class("caption");
        row.add_suffix(&date);
        let delete = gtk::Button::builder()
            .icon_name("user-trash-symbolic")
            .tooltip_text("Move to Trash")
            .valign(gtk::Align::Center)
            .build();
        delete.add_css_class("flat");
        let (this, note) = (Rc::downgrade(self), note.clone());
        delete.connect_clicked(move |_| {
            if let Some(list) = this.upgrade() {
                (list.on_delete)(&note);
            }
        });
        row.add_suffix(&delete);
        row
    }
}

/// A button to choose between light and dark. The choices are drawn as circles,
/// see `COLOR_SCHEME_CSS`.
fn color_scheme_button() -> gtk::MenuButton {
    let choices = gtk::Box::builder().spacing(12).build();
    choices.add_css_class("color-schemes");
    let labels = ["Follow System Style", "Light Style", "Dark Style"];
    for ((name, _), label) in COLOR_SCHEMES.into_iter().zip(labels) {
        let choice = gtk::CheckButton::builder()
            .action_name("win.color-scheme")
            .action_target(&name.to_variant())
            .tooltip_text(label)
            .build();
        choice.add_css_class(name);
        choice.update_property(&[gtk::accessible::Property::Label(label)]);
        choices.append(&choice);
    }
    let button = gtk::MenuButton::builder()
        .icon_name("notebook-color-scheme-symbolic")
        .tooltip_text("Color Scheme")
        .popover(&gtk::Popover::builder().child(&choices).build())
        .build();
    button.update_property(&[gtk::accessible::Property::Label("Color Scheme")]);
    button
}

/// Whether the system clock is set to AM/PM. Desktops without this setting get
/// 24-hour times.
fn uses_twelve_hour_clock() -> bool {
    const SCHEMA: &str = "org.gnome.desktop.interface";
    const KEY: &str = "clock-format";
    // Opening a missing schema or key would end the program, so look first.
    gio::SettingsSchemaSource::default()
        .and_then(|source| source.lookup(SCHEMA, true))
        .is_some_and(|schema| {
            schema.has_key(KEY) && gio::Settings::new(SCHEMA).string(KEY) == "12h"
        })
}

/// "14:05" or "2:05 PM" today, "3 Mar" this year, "3 Mar 2024" before that.
fn date(time: SystemTime, twelve_hour: bool) -> String {
    let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let text = || {
        let then = glib::DateTime::from_unix_local(seconds)?;
        let now = glib::DateTime::now_local()?;
        let format = if then.year() != now.year() {
            "%-d %b %Y"
        } else if then.day_of_year() != now.day_of_year() {
            "%-d %b"
        } else if twelve_hour {
            "%-I:%M %p"
        } else {
            "%H:%M"
        };
        then.format(format)
    };
    text().map(Into::into).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_follow_the_clock_format() {
        let now = glib::DateTime::now_local().unwrap();
        for (hour, minute, short, long) in
            [(0, 5, "12:05 AM", "00:05"), (12, 0, "12:00 PM", "12:00"), (15, 7, "3:07 PM", "15:07")]
        {
            let (year, month, day) = now.ymd();
            let then = glib::DateTime::from_local(year, month, day, hour, minute, 0.0).unwrap();
            let time = UNIX_EPOCH + std::time::Duration::from_secs(then.to_unix() as u64);
            assert_eq!((date(time, true), date(time, false)), (short.into(), long.into()));
        }
    }
}
