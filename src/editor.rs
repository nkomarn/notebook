//! The note editor: a GtkTextView whose tags and line prefixes mirror markdown.
//!
//! What a line is (bullet, checkbox, ...) is decided by its visible prefix, so
//! the buffer holds the state, together with a tag on the prefix of nested items.
//! `normalize` runs after every user action and
//! repairs whatever the edit left behind: list continuation, numbering, tags.

use crate::markdown::{self, Attr, Header, Kind, Line, Sources, Span, Style};
use crate::settings::DEFAULT_ZOOM;
use crate::store::{self, Store};
use crate::view::NoteView;
use crate::with;
use adw::prelude::*;
use gtk::{gdk, gio, glib, graphene, pango};
use std::borrow::Borrow;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

const SAVE_DELAY: Duration = Duration::from_millis(500);
/// Save at least this often while typing without a pause.
const MAX_SAVE_DELAY: Duration = Duration::from_secs(5);
/// How long to let other programs finish changing a file before reading it.
const SETTLE_DELAY: Duration = Duration::from_millis(200);
/// How long to stop typing for a new note to get its title.
const TITLE_DELAY: Duration = Duration::from_secs(1);
const CONFLICT: &str = "This note was changed outside Notebook";
const NEW_NOTE: &str = "New Note";
/// Width of the title in characters. Leaves room beside it to drag the window.
const TITLE_WIDTH: i32 = 36;
/// The widest the text gets with margins, and the width where they start.
const TEXT_WIDTH: i32 = 760;
const MARGINS_FROM: i32 = 400;
const MAX_HISTORY: usize = 200;
/// GTK's emoji picker takes hundreds of megabytes, and never gives them back.
const NO_PICKER: gtk::InputHints = gtk::InputHints::NO_EMOJI;
/// A note is laid out once nothing has moved for this many frames.
const PLACE_FRAMES: u32 = 20;
const PLACE_TIMEOUT: Duration = Duration::from_secs(10);
/// Pixels at 100 % zoom.
const LIST_INDENT: f64 = 24.0;
/// How much further in each level of a list is.
const LEVEL_INDENT: f64 = 32.0;
/// The marks of bullet lists, by level. Deeper ones start over.
const BULLETS: [&str; 3] = ["•", "◦", "▪"];
/// From the left edge of a checkbox to its text.
const CHECK_INDENT: f64 = 32.0;
/// The tag with the address of a link is named after it, with this in front.
const LINK_TAG: &str = "link:";
/// Text of finished items. Readable on both light and dark backgrounds.
const DONE_COLOR: &str = "#808080";
/// Text outside the focused lines. See-through, to be faint on any background.
const UNFOCUSED_COLOR: gdk::RGBA = gdk::RGBA::new(0.5, 0.5, 0.5, 0.5);
const UNFOCUSED_CHECK_OPACITY: f64 = 0.4;
/// Shades that a line goes through when it gains or loses focus.
const FADE_STEPS: usize = 10;
/// In microseconds.
const FADE_STEP_TIME: i64 = 18_000;
/// Checkbox characters are spaced out until the text after them lines up with
/// the checklist indent. Pango drops half the spacing at the start of a line.
const CHECK_SPACING: f64 = 30.0;

/// Why a note was not saved.
#[derive(Debug)]
pub enum SaveError {
    /// Another program changed the file, and the user has yet to pick a version.
    Conflict,
    Io(io::Error),
}

impl From<io::Error> for SaveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Conflict => f.write_str("it was changed outside Notebook"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum List {
    Check,
    Bullet,
    Number,
}

struct Snapshot {
    /// Shared with neighboring snapshots where the lines are the same.
    lines: Vec<Rc<Line>>,
    cursor: i32,
}

/// The tags for one shade on the way to `Tags::unfocused`.
struct Fade {
    plain: gtk::TextTag,
    /// For finished items, which start from another color.
    done: gtk::TextTag,
}

/// The tags for one shade between open and finished items.
struct CheckFade {
    focused: gtk::TextTag,
    /// For grayed out lines, where only the strikethrough changes.
    unfocused: gtk::TextTag,
}

struct LinkDialog {
    dialog: adw::AlertDialog,
    text: adw::EntryRow,
    address: adw::EntryRow,
}

struct Checking {
    /// At the start of the line.
    mark: gtk::TextMark,
    /// From 0 for open to `FADE_STEPS` for finished.
    shade: usize,
}

struct Tags {
    bold: gtk::TextTag,
    italic: gtk::TextTag,
    underline: gtk::TextTag,
    /// On all links, for their look. Each has another tag for its address.
    link: gtk::TextTag,
    list: gtk::TextTag,
    checklist: gtk::TextTag,
    /// For nested items, by level: checkboxes, and other marks.
    nested: Vec<[gtk::TextTag; 2]>,
    /// On the prefix of every list item, to tell those of nested items from
    /// text that looks the same.
    prefix: gtk::TextTag,
    done: gtk::TextTag,
    check_fades: Vec<CheckFade>,
    fades: Vec<Fade>,
    unfocused: gtk::TextTag,
    check: gtk::TextTag,
}

/// How long the toolbar stays after it was last needed.
const TOOLBAR_DELAY: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 2500 });
/// How near the bottom of the page the mouse brings it back.
const TOOLBAR_REACH: f64 = 100.0;

/// How far a place in the controller's widget is from its bottom.
fn height_below(controller: &impl IsA<gtk::EventController>, y: f64) -> f64 {
    controller.widget().map_or(f64::MAX, |widget| f64::from(widget.height()) - y)
}

pub struct Editor {
    pub page: adw::NavigationPage,
    pub view: NoteView,
    clamp: adw::ClampScrollable,
    buffer: gtk::TextBuffer,
    tags: Tags,
    format_buttons: Vec<(Attr, gtk::ToggleButton)>,
    list_buttons: Vec<(List, gtk::ToggleButton)>,
    link_button: gtk::ToggleButton,
    link_dialog: RefCell<Option<LinkDialog>>,
    /// Where the link is that the context menu is about.
    menu_link: Cell<Option<i32>>,
    on_message: Box<dyn Fn(&str)>,
    /// Whether to gray out all lines but the current one.
    focus_mode: Cell<bool>,
    /// Whether lines are fading for focus mode.
    fading: Cell<bool>,
    /// Checklist items whose text is fading after being checked or unchecked.
    checking: RefCell<Vec<Checking>>,
    zoom: Cell<i32>,
    zoom_css: gtk::CssProvider,
    /// Holds the scroll position while zooming.
    top: gtk::TextMark,
    /// Whether to follow the cursor, while a zoom is being laid out.
    follow_cursor: Cell<Option<bool>>,
    /// Frames shown since the last zoom.
    zoom_frames: Cell<u32>,
    /// The text to keep at the top of the window until the note is laid out.
    place: gtk::TextMark,
    /// When to give up on that. None if there is nothing to wait for.
    place_until: Cell<Option<Instant>>,

    store: Store,
    path: RefCell<Option<PathBuf>>,
    /// The note as this editor writes it, when it was last loaded or saved.
    saved: RefCell<String>,
    /// Hash of the file as last read or written, to notice changes by other
    /// programs. None if there is no file.
    disk: Cell<Option<u64>>,
    monitor: RefCell<Option<gio::FileMonitor>>,
    settle_timer: RefCell<Option<glib::SourceId>>,
    /// Asks which version to keep after such a change. Shown until decided.
    conflict_bar: gtk::Revealer,
    keep_button: gtk::Button,
    disk_button: gtk::Button,
    sources: RefCell<Sources>,
    save_timer: RefCell<Option<glib::SourceId>>,
    unsaved_since: Cell<Option<Instant>>,

    /// Fades away when it is not needed.
    toolbar: gtk::Box,
    toolbar_timer: RefCell<Option<glib::SourceId>>,
    /// Where the mouse was last seen on the page.
    pointer: Cell<Option<(f64, f64)>>,

    title_stack: gtk::Stack,
    title_button: gtk::Button,
    title_label: gtk::Label,
    title_entry: gtk::Entry,
    header: RefCell<Option<Header>>,
    /// Whether the note is new, and still to be named after its text.
    auto_title: Cell<bool>,
    title_timer: RefCell<Option<glib::SourceId>>,

    history: RefCell<Vec<Snapshot>>,
    position: Cell<usize>,

    /// Style that the next typed character gets.
    style: Cell<Style>,
    inserting: Cell<bool>,
    /// The text just inserted.
    inserted: RefCell<String>,
    /// Prefix text that the insertion in progress pushes out of place.
    displaced: RefCell<String>,
    /// Prefix characters to remove once the deletion in progress is done.
    joining: Cell<i32>,
    items: RefCell<Option<Rc<[Item]>>>,
    /// Whether there were nested items after the last edit.
    nested: Cell<bool>,
    /// Numbers that lists may start with, other than 1.
    starts: RefCell<HashSet<u32>>,
    /// Set while this module edits the buffer itself.
    busy: Cell<bool>,
}

fn hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Where a line of the old text is in the new one, or about where it was.
fn follow_line(old: &[Rc<Line>], new: &[Line], line: usize) -> usize {
    let same_start = old.iter().zip(new).take_while(|(old, new)| ***old == **new).count();
    let same_end =
        old.iter().rev().zip(new.iter().rev()).take_while(|(old, new)| ***old == **new).count();
    let moved = if line >= same_start && line + same_end >= old.len() {
        (line + new.len()).saturating_sub(old.len())
    } else {
        line
    };
    moved.min(new.len().saturating_sub(1))
}

/// How much of a fade has passed after this many steps, slower at both ends.
fn eased(step: usize) -> f32 {
    let t = step as f32 / FADE_STEPS as f32;
    t * t * (3.0 - 2.0 * t)
}

fn mix(a: gdk::RGBA, b: gdk::RGBA, part: f32) -> gdk::RGBA {
    let mix = |a: f32, b: f32| a + (b - a) * part;
    gdk::RGBA::new(
        mix(a.red(), b.red()),
        mix(a.green(), b.green()),
        mix(a.blue(), b.blue()),
        mix(a.alpha(), b.alpha()),
    )
}

/// A list prefix as shown: a tab for each level, a mark, and a space.
fn prefix(kind: Kind, level: u8) -> String {
    let mark = match kind {
        Kind::Plain => return String::new(),
        Kind::Bullet => BULLETS[usize::from(level) % BULLETS.len()].into(),
        Kind::Number(n) if level > 0 => format!("{}.", markdown::letters(n)),
        Kind::Number(n) => format!("{n}."),
        Kind::Check(false) => "☐".into(),
        Kind::Check(true) => "☑".into(),
    };
    format!("{}{mark} ", "\t".repeat(level.into()))
}

/// What a line in the buffer is.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Item {
    kind: Kind,
    level: u8,
    /// Length of its prefix in characters.
    skip: i32,
    /// Whether the prefix has the right mark for the level.
    exact: bool,
    /// Whether nothing below can be nested in an item above.
    ends_list: bool,
    /// Whether it is part of a code block, which has no formatting.
    fenced: bool,
}

const PLAIN: Item =
    Item { kind: Kind::Plain, level: 0, skip: 0, exact: true, ends_list: false, fenced: false };

/// What a line is that starts with this text, if it is not nested.
fn classify(text: &str) -> Item {
    let marks = [('•', Kind::Bullet), ('☐', Kind::Check(false)), ('☑', Kind::Check(true))];
    for (_, kind) in marks.into_iter().filter(|(mark, _)| text.starts_with(*mark)) {
        if text.starts_with(&prefix(kind, 0)) {
            return Item { kind, skip: 2, ..PLAIN };
        }
    }
    if let Some((n, len)) = markdown::number_prefix(text) {
        return Item { kind: Kind::Number(n), skip: len as i32, ..PLAIN };
    }
    PLAIN
}

/// Whether this text could start with a prefix that `classify` does not know.
/// Looking for the tag on all lines would be slow.
fn may_be_prefix(text: &str) -> bool {
    let mark = text.split(' ').next().unwrap_or_default();
    let letters = mark.strip_suffix('.');
    mark.starts_with('\t')
        || BULLETS.contains(&mark)
        || letters.is_some_and(|letters| markdown::from_letters(letters).is_some())
}

/// Reads text that is known to be a prefix. Any mark can be at any level, as
/// edits can change the level only.
fn read_prefix(text: &str) -> Option<Item> {
    let mark = text.trim_start_matches('\t');
    let level = u8::try_from(text.len() - mark.len()).ok()?;
    let mark = mark.strip_suffix(' ')?;
    let kind = match mark {
        "☐" => Kind::Check(false),
        "☑" => Kind::Check(true),
        _ if BULLETS.contains(&mark) => Kind::Bullet,
        _ => {
            let number = mark.strip_suffix('.')?;
            Kind::Number(number.parse().ok().or_else(|| markdown::from_letters(number))?)
        }
    };
    let exact = prefix(kind, level) == text;
    Some(Item { kind, level, skip: text.chars().count() as i32, exact, ..PLAIN })
}

impl Editor {
    pub fn new(store: Store, on_message: impl Fn(&str) + 'static) -> Rc<Self> {
        let buffer = gtk::TextBuffer::builder().enable_undo(false).build();
        let tag = |tag: gtk::TextTag| {
            buffer.tag_table().add(&tag);
            tag
        };
        // The view draws the lines, as Pango can't move them. Pango's own are kept
        // for screen readers, but invisible: an alpha of zero means "not set".
        let underlined = || {
            gtk::TextTag::builder()
                .underline(pango::Underline::Single)
                .underline_rgba(&gdk::RGBA::BLACK.with_alpha(0.0001))
        };
        let tags = Tags {
            list: tag(gtk::TextTag::builder().build()),
            // Overrides `list`, so that boxes line up with plain text.
            checklist: tag(gtk::TextTag::builder().left_margin(LIST_INDENT as i32).build()),
            // Overrides the indentation of both.
            nested: (0..markdown::MAX_LEVEL)
                .map(|_| [(); 2].map(|()| tag(gtk::TextTag::builder().build())))
                .collect(),
            prefix: tag(gtk::TextTag::builder().build()),
            bold: tag(gtk::TextTag::builder().weight(700).build()),
            italic: tag(gtk::TextTag::builder().style(pango::Style::Italic).build()),
            underline: tag(underlined().build()),
            link: tag(underlined().style(pango::Style::Italic).build()),
            done: tag(gtk::TextTag::builder().strikethrough(true).foreground(DONE_COLOR).build()),
            // After the other colors and before `check`, as later tags win.
            check_fades: (1..FADE_STEPS)
                .map(|_| CheckFade {
                    focused: tag(gtk::TextTag::builder().strikethrough(true).build()),
                    unfocused: tag(gtk::TextTag::builder().strikethrough(true).build()),
                })
                .collect(),
            fades: (1..FADE_STEPS)
                .map(|_| Fade {
                    plain: tag(gtk::TextTag::builder().build()),
                    done: tag(gtk::TextTag::builder().build()),
                })
                .collect(),
            unfocused: tag(gtk::TextTag::builder().foreground_rgba(&UNFOCUSED_COLOR).build()),
            check: tag(
                gtk::TextTag::builder()
                    // Invisible. Pango takes an alpha of zero as "not set".
                    .foreground_rgba(&gdk::RGBA::BLACK.with_alpha(0.0001))
                    // Other fonts could be taller, and the cursor and the line with them.
                    .fallback(false)
                    .build(),
            ),
        };
        let mut faint = vec![(tags.unfocused.clone(), UNFOCUSED_CHECK_OPACITY)];
        for (i, fade) in tags.fades.iter().enumerate() {
            let opacity = 1.0 - (1.0 - UNFOCUSED_CHECK_OPACITY) * f64::from(eased(i + 1));
            faint.extend([(fade.plain.clone(), opacity), (fade.done.clone(), opacity)]);
        }
        let view = NoteView::new(&buffer, &tags.check, faint);
        view.set_underlined(vec![tags.link.clone(), tags.underline.clone()]);
        view.set_monospace(true);
        view.set_input_hints(NO_PICKER);
        // The hint only hides the menu item, not the shortcut.
        view.connect_insert_emoji(|view| view.stop_signal_emission_by_name("insert-emoji"));
        view.set_wrap_mode(gtk::WrapMode::WordChar);
        view.set_top_margin(18);
        view.set_bottom_margin(48);
        view.set_left_margin(LIST_INDENT as i32);
        view.set_right_margin(24);
        view.set_pixels_above_lines(4);
        view.set_pixels_below_lines(4);
        view.set_pixels_inside_wrap(2);
        view.add_css_class("note");
        view.update_property(&[gtk::accessible::Property::Label("Note")]);

        let toolbar = gtk::Box::builder().halign(gtk::Align::Center).build();
        toolbar.add_css_class("toolbar");
        toolbar.add_css_class("note-toolbar");
        let add = |button: &gtk::Button, icon: &str, tooltip: &str| {
            button.set_icon_name(icon);
            button.set_tooltip_text(Some(tooltip));
            button.set_focus_on_click(false);
            button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
            toolbar.append(button);
        };
        let button = |icon: &str, tooltip: &str| {
            let button = gtk::ToggleButton::new();
            add(button.upcast_ref(), icon, tooltip);
            button
        };
        let format_buttons = vec![
            (Attr::Bold, button("format-text-bold-symbolic", "Bold (Ctrl+B)")),
            (Attr::Italic, button("format-text-italic-symbolic", "Italic (Ctrl+I)")),
            (Attr::Underline, button("format-text-underline-symbolic", "Underline (Ctrl+U)")),
        ];
        let link_button = button("notebook-link-symbolic", "Link (Ctrl+K)");
        toolbar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        let list_buttons = vec![
            (List::Check, button("checkbox-checked-symbolic", "Checklist")),
            (List::Bullet, button("view-list-bullet-symbolic", "Bullet List")),
            (List::Number, button("view-list-ordered-symbolic", "Numbered List")),
        ];

        toolbar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        for (icon, tooltip, action) in [
            ("zoom-out-symbolic", "Zoom Out (Ctrl+−)", "win.zoom-out"),
            ("zoom-in-symbolic", "Zoom In (Ctrl++)", "win.zoom-in"),
        ] {
            let button = gtk::Button::builder().action_name(action).build();
            add(&button, icon, tooltip);
        }
        button("format-justify-fill-symbolic", "Full Width").set_action_name(Some("win.wide"));
        button("find-location-symbolic", "Focus Mode (Ctrl+Shift+F)")
            .set_action_name(Some("win.focus-mode"));

        let zoom_css = gtk::CssProvider::new();
        gtk::style_context_add_provider_for_display(
            &view.display(),
            &zoom_css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let top = buffer.create_mark(None, &buffer.start_iter(), true);
        let place = buffer.create_mark(None, &buffer.start_iter(), true);

        let clamp = adw::ClampScrollable::builder().child(&view).build();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&clamp)
            .build();
        scroller.add_css_class("note-scroller");
        let layout = adw::ToolbarView::builder().content(&scroller).build();
        let title_label = gtk::Label::builder()
            .ellipsize(pango::EllipsizeMode::End)
            .max_width_chars(TITLE_WIDTH)
            .build();
        title_label.add_css_class("heading");
        let title_button = gtk::Button::builder()
            .child(&title_label)
            .tooltip_text("Rename")
            .focus_on_click(false)
            .build();
        title_button.add_css_class("flat");
        let title_entry =
            gtk::Entry::builder().max_width_chars(TITLE_WIDTH).input_hints(NO_PICKER).build();
        title_entry.update_property(&[gtk::accessible::Property::Label("Title")]);
        let title_stack = gtk::Stack::builder()
            .hhomogeneous(false)
            .halign(gtk::Align::Center)
            .build();
        title_stack.add_named(&title_button, Some("title"));
        title_stack.add_named(&title_entry, Some("rename"));
        layout.add_top_bar(&adw::HeaderBar::builder().title_widget(&title_stack).build());
        let conflict_label = gtk::Label::builder()
            .label(CONFLICT)
            .wrap(true)
            .xalign(0.0)
            .hexpand(true)
            .build();
        let choice = |label: &str| {
            let button = gtk::Button::builder().label(label).use_underline(true).build();
            button.set_valign(gtk::Align::Center);
            button
        };
        let (disk_button, keep_button) = (choice("Use _Disk Version"), choice("_Keep Mine"));
        let conflict_box = gtk::Box::builder()
            .spacing(6)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(12)
            .margin_end(12)
            .build();
        conflict_box.append(&conflict_label);
        conflict_box.append(&disk_button);
        conflict_box.append(&keep_button);
        let conflict_bar = gtk::Revealer::builder().child(&conflict_box).build();
        layout.add_top_bar(&conflict_bar);
        layout.add_bottom_bar(&toolbar);
        let page = adw::NavigationPage::builder().title(NEW_NOTE).tag("editor").child(&layout).build();

        let editor = Rc::new(Self {
            page,
            view,
            clamp,
            buffer,
            tags,
            format_buttons,
            list_buttons,
            link_button,
            link_dialog: RefCell::default(),
            menu_link: Cell::default(),
            on_message: Box::new(on_message),
            focus_mode: Cell::default(),
            fading: Cell::default(),
            checking: RefCell::default(),
            zoom: Cell::default(),
            zoom_css,
            top,
            follow_cursor: Cell::default(),
            zoom_frames: Cell::default(),
            place,
            place_until: Cell::default(),
            store,
            path: RefCell::default(),
            saved: RefCell::default(),
            disk: Cell::default(),
            monitor: RefCell::default(),
            settle_timer: RefCell::default(),
            conflict_bar,
            keep_button,
            disk_button,
            sources: RefCell::default(),
            save_timer: RefCell::default(),
            unsaved_since: Cell::default(),
            toolbar,
            toolbar_timer: RefCell::default(),
            pointer: Cell::default(),
            title_stack,
            title_button,
            title_label,
            title_entry,
            header: RefCell::default(),
            auto_title: Cell::default(),
            title_timer: RefCell::default(),
            history: RefCell::default(),
            position: Cell::default(),
            style: Cell::default(),
            inserting: Cell::default(),
            inserted: RefCell::default(),
            displaced: RefCell::default(),
            joining: Cell::default(),
            items: RefCell::default(),
            nested: Cell::default(),
            starts: RefCell::default(),
            busy: Cell::default(),
        });
        editor.set_zoom(DEFAULT_ZOOM);
        editor.set_wide(false);
        editor.connect(&layout);
        editor.show("");
        editor
    }

    fn connect(self: &Rc<Self>, layout: &adw::ToolbarView) {
        self.connect_title();
        self.connect_links();
        self.connect_toolbar(&layout);
        for (button, keep_mine) in [(&self.keep_button, true), (&self.disk_button, false)] {
            let this = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                with(&this, |e| {
                    e.report(e.resolve(keep_mine));
                    e.view.grab_focus();
                });
            });
        }
        for (format, button) in &self.format_buttons {
            let (this, format) = (Rc::downgrade(self), *format);
            button.connect_clicked(move |_| with(&this, |e| e.toggle_format(format)));
        }
        for (list, button) in &self.list_buttons {
            let (this, list) = (Rc::downgrade(self), *list);
            button.connect_clicked(move |_| with(&this, |e| e.toggle_list(list)));
        }

        let this = Rc::downgrade(self);
        self.buffer.connect_insert_text(move |_, at, text| {
            with(&this, |e| {
                if !e.busy.get() {
                    e.inserting.set(true);
                    e.displaced.replace(e.split_prefix(at, text));
                }
            });
        });
        let this = Rc::downgrade(self);
        self.buffer.connect_local("insert-text", true, move |args| {
            let (Ok(end), Ok(text)) = (args[1].get::<gtk::TextIter>(), args[2].get::<&str>())
            else {
                return None;
            };
            with(&this, |e| {
                if e.inserting.replace(false) {
                    e.after_insert(&end, text);
                }
            });
            None
        });
        let this = Rc::downgrade(self);
        self.buffer.connect_delete_range(move |_, start, end| {
            with(&this, |e| {
                if !e.busy.get() {
                    e.joining.set(e.leftover_prefix(start, end));
                }
                // The selection changes before `changed` is emitted.
                e.items.take();
            });
        });
        let this = Rc::downgrade(self);
        self.buffer.connect_local("delete-range", true, move |args| {
            let start = args[1].get::<gtk::TextIter>().ok()?;
            with(&this, |e| {
                let count = e.joining.take();
                if count > 0 {
                    let (mut start, mut end) = (start, start);
                    end.forward_chars(count);
                    e.busy.set(true);
                    e.buffer.delete(&mut start, &mut end);
                    e.busy.set(false);
                }
            });
            None
        });
        let this = Rc::downgrade(self);
        self.buffer.connect_end_user_action(move |_| with(&this, |e| e.normalize()));
        let this = Rc::downgrade(self);
        self.buffer.connect_changed(move |_| {
            with(&this, |e| {
                e.items.take();
                if !e.busy.get() {
                    e.schedule_save();
                }
            });
        });
        let this = Rc::downgrade(self);
        let tagged = move |tag: &gtk::TextTag| {
            with(&this, |e| {
                if *tag == e.tags.prefix {
                    e.items.take();
                }
            });
        };
        let changed = tagged.clone();
        self.buffer.connect_apply_tag(move |_, tag, _, _| changed(tag));
        self.buffer.connect_remove_tag(move |_, tag, _, _| tagged(tag));
        let this = Rc::downgrade(self);
        self.buffer.connect_cursor_position_notify(move |_| {
            with(&this, |e| {
                if !e.inserting.get() && !e.busy.get() {
                    e.cursor_moved();
                }
            });
        });
        let this = Rc::downgrade(self);
        self.buffer.connect_has_selection_notify(move |_| {
            with(&this, |e| {
                if !e.busy.get() {
                    e.sync_buttons();
                    e.sync_focus();
                }
            });
        });

        // Backspace right after a list prefix removes the whole prefix.
        let this = Rc::downgrade(self);
        self.view.connect_backspace(move |view| {
            with(&this, |e| {
                if e.remove_prefix_at_cursor() {
                    view.stop_signal_emission_by_name("backspace");
                }
            });
        });

        // Formatted pastes arrive in pieces, so start them after the prefix.
        let this = Rc::downgrade(self);
        self.view.connect_paste_clipboard(move |_| {
            with(&this, |e| {
                let mut at = e.cursor();
                let skip = e.items()[at.line() as usize].skip;
                if !e.buffer.has_selection() && at.line_offset() < skip {
                    at.set_line_offset(skip);
                    e.buffer.place_cursor(&at);
                }
            });
        });

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            use gdk::ModifierType as M;
            let deeper = match key {
                _ if modifiers.intersects(M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK) => None,
                gdk::Key::Tab if !modifiers.contains(M::SHIFT_MASK) => Some(true),
                gdk::Key::Tab | gdk::Key::ISO_Left_Tab => Some(false),
                _ => None,
            };
            let nested = deeper.zip(this.upgrade()).is_some_and(|(deeper, e)| e.nest(deeper));
            if nested { glib::Propagation::Stop } else { glib::Propagation::Proceed }
        });
        self.view.add_controller(keys);

        let click = gtk::GestureClick::new();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = Rc::downgrade(self);
        click.connect_pressed(move |gesture, _, x, y| {
            with(&this, |e| {
                let control = gdk::ModifierType::CONTROL_MASK;
                if gesture.current_event_state().contains(control)
                    && let Some(address) = e.link_under(x, y).and_then(|at| e.link_at(&at))
                {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    e.open_link(&address);
                    return;
                }
                if let Some(line) = e.checkbox_at(x, y) {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    e.toggle_check(line);
                }
            });
        });
        self.view.add_controller(click);

        // Whatever the user does is more important than going back to a place.
        let any = gtk::EventControllerLegacy::new();
        any.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = Rc::downgrade(self);
        any.connect_event(move |_, event| {
            use gdk::EventType as E;
            let kinds = [E::KeyPress, E::ButtonPress, E::Scroll, E::TouchBegin, E::TouchpadHold];
            if kinds.contains(&event.event_type()) {
                with(&this, |e| e.place_until.set(None));
            }
            glib::Propagation::Proceed
        });
        self.page.add_controller(any);

        let motion = gtk::EventControllerMotion::new();
        let this = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            with(&this, |e| {
                let name = e.cursor_name(x, y);
                if e.view.cursor().and_then(|c| c.name()).as_deref() != Some(name) {
                    e.view.set_cursor(gdk::Cursor::from_name(name, None).as_ref());
                }
            });
        });
        self.view.add_controller(motion);
    }

    // ---- Links ----

    fn connect_links(self: &Rc<Self>) {
        let style = adw::StyleManager::default();
        let this = Rc::downgrade(self);
        let color = move |style: &adw::StyleManager| {
            // Stands out from the text, which is a little softer.
            let color = if style.is_dark() { gdk::RGBA::WHITE } else { gdk::RGBA::BLACK };
            with(&this, |e| e.tags.link.set_foreground_rgba(Some(&color)));
        };
        color(&style);
        style.connect_dark_notify(color);

        let this = Rc::downgrade(self);
        self.link_button.connect_clicked(move |_| {
            with(&this, |e| {
                e.edit_link();
                // Clicking has toggled it.
                e.sync_buttons();
            });
        });

        let actions = gio::SimpleActionGroup::new();
        let action = |name: &str, run: fn(&Rc<Self>, gtk::TextIter)| {
            let action = gio::SimpleAction::new(name, None);
            let this = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                with(&this, |e| {
                    if let Some(at) = e.menu_link.get() {
                        run(e, e.buffer.iter_at_offset(at));
                    }
                });
            });
            actions.add_action(&action);
        };
        action("open", |e, at| {
            if let Some(address) = e.link_at(&at) {
                e.open_link(&address);
            }
        });
        action("copy", |e, at| {
            if let Some(address) = e.link_at(&at) {
                e.view.clipboard().set_text(&address);
                (e.on_message)("Link copied");
            }
        });
        action("edit", |e, at| {
            let (start, end) = e.link_range(at);
            e.show_link_dialog(start, end);
        });
        action("remove", |e, at| {
            let (start, end) = e.link_range(at);
            e.edit(|| e.set_link(&start, &end, None));
        });
        self.view.insert_action_group("link", Some(&actions));

        // GTK shows the menu right after this.
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = Rc::downgrade(self);
        click.connect_pressed(move |_, _, x, y| {
            with(&this, |e| e.prepare_menu(e.link_under(x, y)));
        });
        self.view.add_controller(click);
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            if matches!(key, gdk::Key::Menu | gdk::Key::F10) {
                with(&this, |e| e.prepare_menu(e.link_at_cursor()));
            }
            glib::Propagation::Proceed
        });
        self.view.add_controller(keys);
        self.prepare_menu(None);

        self.view.set_has_tooltip(true);
        let this = Rc::downgrade(self);
        self.view.connect_query_tooltip(move |_, x, y, _, tooltip| {
            let address = this.upgrade().and_then(|e| e.link_at(&e.link_under(x.into(), y.into())?));
            if let Some(address) = &address {
                tooltip.set_text(Some(&format!("{address}\nCtrl+click to open")));
            }
            address.is_some()
        });
    }

    /// Adds what can be done with this link to the context menu, or an item to
    /// make one.
    fn prepare_menu(&self, link: Option<gtk::TextIter>) {
        self.menu_link.set(link.map(|at| at.offset()));
        let menu = gio::Menu::new();
        if link.is_some() {
            menu.append(Some("_Open Link"), Some("link.open"));
            menu.append(Some("Copy _Link"), Some("link.copy"));
            menu.append(Some("_Edit Link…"), Some("link.edit"));
            menu.append(Some("_Remove Link"), Some("link.remove"));
        } else {
            menu.append(Some("Insert _Link…"), Some("win.link"));
        }
        // In a section, to be set apart from the other items.
        let section = gio::Menu::new();
        section.append_section(None, &menu);
        self.view.set_extra_menu(Some(&section));
    }

    /// The address that the character here links to.
    fn link_at(&self, at: &gtk::TextIter) -> Option<Rc<str>> {
        if !at.has_tag(&self.tags.link) {
            return None;
        }
        at.tags().iter().rev().find_map(|tag| Some(tag.name()?.strip_prefix(LINK_TAG)?.into()))
    }

    /// The linked character at these widget coordinates.
    fn link_under(&self, x: f64, y: f64) -> Option<gtk::TextIter> {
        let (x, y) =
            self.view.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
        self.view.iter_at_location(x, y).filter(|at| at.has_tag(&self.tags.link))
    }

    /// The mouse cursor for these widget coordinates: a hand over what reacts to
    /// clicks.
    fn cursor_name(&self, x: f64, y: f64) -> &'static str {
        let clickable = self.checkbox_at(x, y).is_some() || self.link_under(x, y).is_some();
        if clickable { "pointer" } else { "text" }
    }

    /// A character of the link that the cursor is in, or right next to.
    fn link_at_cursor(&self) -> Option<gtk::TextIter> {
        let at = self.cursor();
        let mut before = at;
        before.backward_char();
        [at, before].into_iter().find(|at| at.has_tag(&self.tags.link))
    }

    /// Where the link around this character starts and ends.
    fn link_range(&self, at: gtk::TextIter) -> (gtk::TextIter, gtk::TextIter) {
        let address = self.link_at(&at);
        let (mut start, mut end) = (at, at);
        while !start.starts_line() {
            let mut before = start;
            before.backward_char();
            if self.link_at(&before) != address {
                break;
            }
            start = before;
        }
        while !end.ends_line() && self.link_at(&end) == address {
            end.forward_char();
        }
        (start, end)
    }

    /// Makes this text link to an address, or to nothing.
    fn set_link(&self, start: &gtk::TextIter, end: &gtk::TextIter, address: Option<&str>) {
        let mut old = HashSet::new();
        let mut at = *start;
        while at < *end {
            let is_address =
                |tag: &gtk::TextTag| tag.name().is_some_and(|name| name.starts_with(LINK_TAG));
            old.extend(at.tags().into_iter().filter(is_address));
            if !at.forward_to_tag_toggle(None::<&gtk::TextTag>) {
                break;
            }
        }
        for tag in old {
            self.buffer.remove_tag(&tag, start, end);
        }
        if let Some(address) = address {
            let (name, table) = (format!("{LINK_TAG}{address}"), self.buffer.tag_table());
            let tag = table.lookup(&name).unwrap_or_else(|| {
                let tag = gtk::TextTag::new(Some(&name));
                table.add(&tag);
                tag
            });
            self.set_tag(&tag, start, end, true);
        }
        self.set_tag(&self.tags.link, start, end, address.is_some());
    }

    fn open_link(self: &Rc<Self>, address: &str) {
        let window = self.view.root().and_downcast::<gtk::Window>();
        let this = Rc::downgrade(self);
        gtk::UriLauncher::new(address).launch(
            window.as_ref(),
            gio::Cancellable::NONE,
            move |opened| {
                if let Err(error) = opened
                    && !error.matches(gtk::DialogError::Dismissed)
                {
                    with(&this, |e| (e.on_message)(&format!("Couldn’t open link: {error}")));
                }
            },
        );
    }

    /// Asks for the address of the selected text, of the link at the cursor, or
    /// of new text.
    pub fn edit_link(self: &Rc<Self>) {
        let (mut start, end) = match self.buffer.selection_bounds() {
            Some(selected) => selected,
            None => match self.link_at_cursor() {
                Some(at) => self.link_range(at),
                None => (self.cursor(), self.cursor()),
            },
        };
        // List marks can't be part of a link.
        let skip = self.items()[start.line() as usize].skip;
        if start.line_offset() < skip {
            start.set_line_offset(skip);
        }
        let end = end.max(start);
        self.show_link_dialog(start, end);
    }

    fn show_link_dialog(self: &Rc<Self>, start: gtk::TextIter, end: gtk::TextIter) {
        if self.link_dialog.borrow().is_some() {
            return;
        }
        let before: String = self.buffer.text(&start, &end, true).into();
        let mut at = start;
        let mut old = self.link_at(&at).filter(|_| start < end);
        while old.is_none() && at.forward_to_tag_toggle(Some(&self.tags.link)) && at < end {
            old = self.link_at(&at);
        }

        let text = adw::EntryRow::builder().title("Text").activates_default(true).build();
        text.set_input_hints(NO_PICKER);
        text.set_text(&before);
        // Several lines stay as they are.
        text.set_visible(!before.contains('\n'));
        let address = adw::EntryRow::builder().title("Address").activates_default(true).build();
        address.set_input_purpose(gtk::InputPurpose::Url);
        address.set_input_hints(NO_PICKER);
        address.set_text(old.as_deref().unwrap_or_default());
        let rows = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
        rows.add_css_class("boxed-list");
        rows.append(&text);
        rows.append(&address);

        let heading = if old.is_some() { "Edit Link" } else { "Insert Link" };
        let dialog = adw::AlertDialog::new(Some(heading), None);
        dialog.set_extra_child(Some(&rows));
        dialog.add_response("cancel", "_Cancel");
        if old.is_some() {
            dialog.add_response("remove", "_Remove Link");
            dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        }
        dialog.add_response("apply", if old.is_some() { "_Save" } else { "_Insert" });
        dialog.set_response_appearance("apply", adw::ResponseAppearance::Suggested);
        dialog.set_response_enabled("apply", old.is_some());
        dialog.set_default_response(Some("apply"));
        dialog.set_close_response("cancel");
        let weak = dialog.downgrade();
        address.connect_changed(move |address| {
            if let Some(dialog) = weak.upgrade() {
                dialog.set_response_enabled("apply", !address.text().trim().is_empty());
            }
        });

        // Changes from outside close the dialog, so these stay right.
        let (from, to) = (start.offset(), end.offset());
        let this = Rc::downgrade(self);
        dialog.connect_response(None, move |_, response| {
            with(&this, |e| {
                let Some(LinkDialog { text, address, .. }) = e.link_dialog.take() else { return };
                let (start, end) = (e.buffer.iter_at_offset(from), e.buffer.iter_at_offset(to));
                match response {
                    "remove" => e.edit(|| e.set_link(&start, &end, None)),
                    "apply" => {
                        let typed = address.text();
                        let address = match &old {
                            Some(old) if **old == *typed => typed.to_string(),
                            _ => markdown::complete_address(&typed),
                        };
                        let text = text.text();
                        // As in the address, so that there is something to see.
                        let text = if text.trim().is_empty() { typed.trim() } else { &text };
                        let text = (*text != before && !before.contains('\n')).then_some(text);
                        e.apply_link(start, end, text, &address);
                    }
                    _ => {}
                }
            });
        });
        dialog.present(Some(&self.view));
        address.grab_focus();
        self.link_dialog.replace(Some(LinkDialog { dialog, text, address }));
    }

    /// Links this text to an address, after replacing it with `text` if given.
    fn apply_link(
        self: &Rc<Self>,
        mut start: gtk::TextIter,
        mut end: gtk::TextIter,
        text: Option<&str>,
        address: &str,
    ) {
        self.edit(|| {
            if let Some(text) = text {
                let style = if start == end { self.style.get() } else { self.style_at(&start) };
                let from = start.offset();
                self.buffer.delete(&mut start, &mut end);
                self.buffer.insert(&mut end, text);
                start = self.buffer.iter_at_offset(from);
                self.apply_style(&start, &end, style);
            }
            self.set_link(&start, &end, Some(address));
            self.buffer.place_cursor(&end);
        });
        self.cursor_moved();
    }

    /// After a closing parenthesis: turn a typed "[text](address)" into a link.
    fn convert_link(&self) {
        let cursor = self.cursor();
        let line = cursor.line();
        let mut start = self.line_start(line);
        let item = self.items()[line as usize];
        start.forward_chars(item.skip);
        if start >= cursor || item.fenced {
            return;
        }
        let from = start.offset();
        let typed = self.buffer.text(&start, &cursor, true);
        let Some((open, close, address)) = markdown::typed_link(&typed) else { return };
        // One undo brings back the literal text.
        self.commit();
        let at = |offset: usize| self.buffer.iter_at_offset(from + offset as i32);
        self.buffer.delete(&mut at(close), &mut self.cursor());
        self.buffer.delete(&mut at(open), &mut at(open + 1));
        self.set_link(&at(open), &at(close - 1), Some(&address));
    }

    // ---- Title ----

    fn connect_title(self: &Rc<Self>) {
        let this = Rc::downgrade(self);
        self.title_button.connect_clicked(move |_| with(&this, |e| e.start_rename()));
        let this = Rc::downgrade(self);
        self.title_entry.connect_activate(move |_| {
            with(&this, |e| {
                e.rename();
                e.view.grab_focus();
            });
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            if key != gdk::Key::Escape {
                return glib::Propagation::Proceed;
            }
            with(&this, |e| {
                e.cancel_rename();
                e.view.grab_focus();
            });
            glib::Propagation::Stop
        });
        self.title_entry.add_controller(keys);
        let focus = gtk::EventControllerFocus::new();
        let this = Rc::downgrade(self);
        focus.connect_leave(move |_| with(&this, |e| e.rename()));
        self.title_entry.add_controller(focus);
    }

    /// Calls `f` whenever the user starts or stops editing the title.
    pub fn connect_renaming(&self, f: impl Fn() + 'static) {
        self.title_stack.connect_visible_child_name_notify(move |_| f());
    }

    pub fn is_renaming(&self) -> bool {
        self.title_stack.visible_child_name().is_some_and(|name| name == "rename")
    }

    fn start_rename(&self) {
        let title = self.header.borrow().as_ref().map(|header| header.title.clone());
        self.title_entry.set_text(&title.or_else(|| self.first_text()).unwrap_or_default());
        self.title_stack.set_visible_child_name("rename");
        self.title_entry.grab_focus();
    }

    fn rename(self: &Rc<Self>) {
        if self.is_renaming() {
            self.finish_rename(true);
            self.autosave();
            self.check_disk();
        }
    }

    fn cancel_rename(self: &Rc<Self>) {
        self.finish_rename(false);
        self.check_disk();
    }

    /// Goes back to showing the title, after changing it to what was entered
    /// if `keep` is set.
    fn finish_rename(&self, keep: bool) {
        if !self.is_renaming() {
            return;
        }
        self.title_stack.set_visible_child_name("title");
        let text = self.title_entry.text();
        let text = text.trim();
        // Closing the entry untouched must not add a heading to a file.
        let unchanged = !self.auto_title.get() && text == self.title_label.text();
        if keep && !text.is_empty() && !unchanged {
            self.set_title(text);
        }
    }

    fn set_title(&self, title: &str) {
        self.auto_title.set(false);
        let header = Header::new(title, self.header.borrow().as_ref());
        self.header.replace(Some(header));
        self.show_title();
    }

    /// Names a new note after its text, once there is any.
    fn fix_title(&self) {
        if self.auto_title.get()
            && let Some(title) = self.first_text()
        {
            self.set_title(&title);
        }
    }

    fn first_text(&self) -> Option<String> {
        self.lines().iter().find_map(markdown::title_from)
    }

    fn show_title(&self) {
        let title = match &*self.header.borrow() {
            Some(header) => Some(header.title.clone()),
            None if self.auto_title.get() => None,
            None => self.first_text(),
        };
        let title = title.unwrap_or_else(|| NEW_NOTE.into());
        self.title_label.set_text(&title);
        self.page.set_title(&title);
    }

    // ---- Fades ----

    fn animated(&self) -> bool {
        // Hidden views show no frames to animate.
        self.view.is_mapped() && self.view.settings().is_gtk_enable_animations()
    }

    /// Calls `step` on every frame with the number of steps to take, until it
    /// returns true.
    fn animate(self: &Rc<Self>, step: impl Fn(&Self, usize) -> bool + 'static) {
        let last = Cell::new(self.view.frame_clock().map_or(0, |clock| clock.frame_time()));
        let this = Rc::downgrade(self);
        self.view.add_tick_callback(move |_, clock| {
            let Some(e) = this.upgrade() else { return glib::ControlFlow::Break };
            let steps = (clock.frame_time() - last.get()) / FADE_STEP_TIME;
            last.set(last.get() + steps * FADE_STEP_TIME);
            if step(&e, steps.clamp(0, FADE_STEPS as i64) as usize) {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    /// Fades the text of a checklist item that was just checked or unchecked.
    fn fade_check(self: &Rc<Self>, line: i32, done: bool) {
        if !self.animated() {
            return;
        }
        let start = self.line_start(line);
        let running = {
            let mut checking = self.checking.borrow_mut();
            let running = !checking.is_empty();
            // An item that is still fading just turns around.
            if !checking.iter().any(|c| self.buffer.iter_at_mark(&c.mark).line() == line) {
                let mark = self.buffer.create_mark(None, &start, true);
                checking.push(Checking { mark, shade: if done { 0 } else { FADE_STEPS } });
            }
            running
        };
        if !running {
            self.color_check_fades();
            self.animate(Self::step_checks);
        }
        // The text has its final look already, so cover that before it shows.
        self.step_checks(1);
    }

    /// Moves the text of each item in `checking` closer to its final look.
    /// Returns whether all are done.
    fn step_checks(&self, steps: usize) -> bool {
        let mut checking = self.checking.borrow_mut();
        let fades = &self.tags.check_fades;
        checking.retain_mut(|item| {
            let start = mark_of(&self.buffer.iter_at_mark(&item.mark));
            let end = self.line_end(start.line());
            let done = start.char() == '☑' && start.has_tag(&self.tags.check);
            let target = if done { FADE_STEPS } else { 0 };
            let next = target.clamp(item.shade.saturating_sub(steps), item.shade + steps);
            let at = |shade: usize| fades.get(shade.checked_sub(1)?);
            if let Some(old) = at(item.shade) {
                self.buffer.remove_tag(&old.focused, &start, &end);
                self.buffer.remove_tag(&old.unfocused, &start, &end);
            }
            item.shade = next;
            if next == target {
                self.buffer.delete_mark(&item.mark);
                return false;
            }
            if let Some(new) = at(next) {
                let unfocused = start.has_tag(&self.tags.unfocused);
                let tag = if unfocused { &new.unfocused } else { &new.focused };
                // Not on the prefix, which is never struck through.
                let mut content = start;
                content.forward_chars(2);
                if content < end {
                    self.buffer.apply_tag(tag, &content, &end);
                }
            }
            true
        });
        if checking.is_empty() {
            // Edits midway can leave parts behind.
            let (start, end) = self.buffer.bounds();
            for fade in fades {
                self.buffer.remove_tag(&fade.focused, &start, &end);
                self.buffer.remove_tag(&fade.unfocused, &start, &end);
            }
        }
        checking.is_empty()
    }

    fn color_check_fades(&self) {
        let done = gdk::RGBA::parse(DONE_COLOR).expect("a valid color");
        for (i, fade) in self.tags.check_fades.iter().enumerate() {
            let part = eased(i + 1);
            let line = |color: gdk::RGBA| color.with_alpha(color.alpha() * part);
            fade.focused.set_foreground_rgba(Some(&mix(self.view.color(), done, part)));
            fade.focused.set_strikethrough_rgba(Some(&line(done)));
            fade.unfocused.set_strikethrough_rgba(Some(&line(UNFOCUSED_COLOR)));
        }
    }

    // ---- Focus mode ----

    pub fn set_focus_mode(self: &Rc<Self>, on: bool) {
        self.focus_mode.set(on);
        self.sync_focus();
    }

    /// Fades the lines without the cursor or selection to gray, in focus mode,
    /// and all others back.
    fn sync_focus(self: &Rc<Self>) {
        let mut at = self.buffer.start_iter();
        let gray = &self.tags.unfocused;
        let any_gray = at.has_tag(gray) || at.forward_to_tag_toggle(Some(gray));
        if !self.focus_mode.get() && !self.fading.get() && !any_gray {
            return;
        }
        if !self.animated() {
            self.step_focus(FADE_STEPS);
            return;
        }
        // Repairs partly tagged lines, and tells if any need to change.
        if self.step_focus(0) || self.fading.replace(true) {
            return;
        }
        self.color_fades();
        self.animate(|e, steps| {
            let settled = e.step_focus(steps);
            e.fading.set(!settled);
            settled
        });
    }

    /// Moves every line up to this many steps closer to its final shade. The
    /// tags hold the state, so edits and further moves can happen midway.
    /// Returns whether all lines are done.
    fn step_focus(&self, steps: usize) -> bool {
        let (start, end) =
            self.buffer.selection_bounds().unwrap_or_else(|| (self.cursor(), self.cursor()));
        let focused = start.line()..=end.line();
        let mut settled = true;
        for line in 0..self.buffer.line_count() {
            let start = self.line_start(line);
            let mut end = start;
            end.forward_line();
            if start == end {
                continue;
            }
            let shade = self.shade(&start);
            let target =
                if self.focus_mode.get() && !focused.contains(&line) { FADE_STEPS } else { 0 };
            let next = target.clamp(shade.saturating_sub(steps), shade + steps);
            settled &= next == target;
            if next != shade {
                if let Some(old) = self.fade(shade) {
                    self.buffer.remove_tag(&old.plain, &start, &end);
                    self.buffer.remove_tag(&old.done, &start, &end);
                }
                if let Some(new) = self.fade(next) {
                    let done = start.char() == '☑' && start.has_tag(&self.tags.check);
                    let tag = if done { &new.done } else { &new.plain };
                    self.buffer.apply_tag(tag, &start, &end);
                }
            }
            // Without steps, check every line, as edits can leave parts behind.
            if next != shade || steps == 0 {
                self.set_tag(&self.tags.unfocused, &start, &end, next == FADE_STEPS);
            }
        }
        if settled && self.fading.get() {
            // Lines joined midway may have several shades.
            let (start, end) = self.buffer.bounds();
            for fade in &self.tags.fades {
                self.buffer.remove_tag(&fade.plain, &start, &end);
                self.buffer.remove_tag(&fade.done, &start, &end);
            }
        }
        settled
    }

    /// How far a line is faded, from 0 to `FADE_STEPS`.
    fn shade(&self, at: &gtk::TextIter) -> usize {
        if at.has_tag(&self.tags.unfocused) {
            return FADE_STEPS;
        }
        // Long notes have many lines, so only look for shades if there are any.
        if !self.fading.get() {
            return 0;
        }
        let shown = |fade: &Fade| at.has_tag(&fade.plain) || at.has_tag(&fade.done);
        self.tags.fades.iter().position(shown).map_or(0, |i| i + 1)
    }

    /// The tags for a shade, except for the first and last, which have none.
    fn fade(&self, shade: usize) -> Option<&Fade> {
        self.tags.fades.get(shade.checked_sub(1)?)
    }

    /// Mixes the shades between the current text colors and the unfocused one.
    fn color_fades(&self) {
        let done = gdk::RGBA::parse(DONE_COLOR).expect("a valid color");
        for (i, fade) in self.tags.fades.iter().enumerate() {
            let part = eased(i + 1);
            fade.plain.set_foreground_rgba(Some(&mix(self.view.color(), UNFOCUSED_COLOR, part)));
            fade.done.set_foreground_rgba(Some(&mix(done, UNFOCUSED_COLOR, part)));
        }
    }

    /// Lets text fill the window, or keeps margins beside it in large ones.
    pub fn set_wide(&self, wide: bool) {
        self.clamp.set_maximum_size(if wide { i32::MAX } else { TEXT_WIDTH });
        self.clamp.set_tightening_threshold(if wide { i32::MAX } else { MARGINS_FROM });
    }

    // ---- Zoom ----

    pub fn zoom(&self) -> i32 {
        self.zoom.get()
    }

    /// Resizes everything in the note, to this many percent of the normal size.
    pub fn set_zoom(self: &Rc<Self>, percent: i32) {
        if self.zoom.replace(percent) == percent {
            return;
        }
        // Keep the cursor in view, or else what was being read. Positions are
        // unreliable until the last zoom is laid out, so decide once for
        // several quick steps.
        let follow_cursor = self.follow_cursor.get().unwrap_or_else(|| {
            let this = Rc::downgrade(self);
            self.view.add_tick_callback(move |_, _| {
                this.upgrade().map_or(glib::ControlFlow::Break, |e| e.settle_zoom())
            });
            let top = self.view.line_at_y(self.view.visible_rect().y()).0;
            self.buffer.move_mark(&self.top, &top);
            self.cursor_visible()
        });
        self.follow_cursor.set(Some(follow_cursor));
        self.zoom_frames.set(0);
        self.place_until.set(None);

        let scale = f64::from(percent) / 100.0;
        let pixels = |size: f64| (size * scale).round() as i32;
        self.zoom_css.load_from_string(&format!("textview.note {{ font-size: {percent}%; }}"));
        self.tags.list.set_left_margin(LIST_INDENT as i32 + pixels(LIST_INDENT));
        self.tags.list.set_indent(-pixels(LIST_INDENT));
        self.tags.checklist.set_indent(-pixels(CHECK_INDENT));
        for (level, tags) in (1..).zip(&self.tags.nested) {
            let mut stops = pango::TabArray::new(level, true);
            for i in 0..level {
                let stop = pixels(LEVEL_INDENT * f64::from(i + 1));
                stops.set_tab(i, pango::TabAlign::Left, stop);
            }
            for (tag, indent) in tags.iter().zip([CHECK_INDENT, LIST_INDENT]) {
                tag.set_indent(-pixels(LEVEL_INDENT * f64::from(level) + indent));
                tag.set_tabs(Some(&stops));
            }
        }
        self.tags.check.set_letter_spacing(pixels(CHECK_SPACING) * pango::SCALE);
        self.view.set_scale(scale as f32);

    }

    /// Scrolls back into place once the new font size has taken effect, which
    /// is a frame after it was set.
    fn settle_zoom(&self) -> glib::ControlFlow {
        let frames = self.zoom_frames.get() + 1;
        self.zoom_frames.set(frames);
        if frames < 2 {
            return glib::ControlFlow::Continue;
        }
        if self.place_until.get().is_some() {
            // Going to another place already.
        } else if self.follow_cursor.get() == Some(true) {
            self.view.scroll_to_mark(&self.buffer.get_insert(), 0.05, false, 0.0, 0.0);
        } else {
            self.view.scroll_to_mark(&self.top, 0.0, true, 0.0, 0.0);
        }
        if frames < 4 {
            return glib::ControlFlow::Continue;
        }
        self.follow_cursor.set(None);
        glib::ControlFlow::Break
    }

    fn cursor_visible(&self) -> bool {
        let visible = self.view.visible_rect();
        let cursor = self.view.iter_location(&self.cursor());
        cursor.y() < visible.y() + visible.height() && cursor.y() + cursor.height() > visible.y()
    }

    // ---- Opening and saving ----

    pub fn open(self: &Rc<Self>, path: &Path) -> io::Result<()> {
        let text = store::load(path)?;
        self.path.replace(Some(path.to_path_buf()));
        self.show(&text);
        Ok(())
    }

    /// The file name of the open note, if it was saved yet.
    pub fn file_name(&self) -> Option<String> {
        Some(self.path.borrow().as_ref()?.file_name()?.to_str()?.into())
    }

    /// The positions of the cursor and of the text at the top of the window.
    pub fn place(&self) -> (i32, i32) {
        if self.place_until.get().is_some() {
            // Not there yet.
            return (self.cursor().offset(), self.buffer.iter_at_mark(&self.place).offset());
        }
        let y = self.view.visible_rect().y();
        let (mut top, _) = self.view.line_at_y(y);
        loop {
            // Long lines are wrapped, so look for the right part.
            let area = self.view.iter_location(&top);
            if area.y() + area.height() > y || !self.view.forward_display_line(&mut top) {
                break;
            }
        }
        // At the very top, there is a margin above the text.
        let scrolled = self.view.vadjustment().is_some_and(|a| a.value() > 0.0);
        (self.cursor().offset(), if scrolled { top.offset() } else { 0 })
    }

    /// Goes back to what `place` returned. The note may be shorter by now.
    pub fn go_to_place(self: &Rc<Self>, (cursor, top): (i32, i32)) {
        self.buffer.place_cursor(&self.buffer.iter_at_offset(cursor));
        self.buffer.move_mark(&self.place, &self.buffer.iter_at_offset(top));
        let running = self.place_until.replace(Some(Instant::now() + PLACE_TIMEOUT)).is_some();
        if running {
            return;
        }
        // Long notes are laid out bit by bit, which moves everything below. So
        // stay with the text until that is done.
        let (this, still, height) = (Rc::downgrade(self), Cell::new(0), Cell::new(0.0));
        self.view.add_tick_callback(move |view, _| {
            let (Some(e), Some(scroll)) = (this.upgrade(), view.vadjustment()) else {
                return glib::ControlFlow::Break;
            };
            let Some(until) = e.place_until.get() else { return glib::ControlFlow::Break };
            let at = e.buffer.iter_at_mark(&e.place);
            let off = if at.is_start() {
                // Includes the margin above the text.
                -scroll.value()
            } else {
                f64::from(view.iter_location(&at).y() - view.visible_rect().y())
            };
            let before = scroll.value();
            scroll.set_value(before + off);
            let moved = scroll.value() != before || height.replace(scroll.upper()) != scroll.upper();
            still.set(if moved { 0 } else { still.get() + 1 });
            if still.get() < PLACE_FRAMES && Instant::now() < until {
                return glib::ControlFlow::Continue;
            }
            e.place_until.set(None);
            glib::ControlFlow::Break
        });
    }

    pub fn open_new(self: &Rc<Self>) {
        self.path.replace(None);
        self.show("");
    }

    fn show(self: &Rc<Self>, text: &str) {
        self.place_until.set(None);
        self.finish_rename(false);
        self.cancel_timer();
        self.cancel_title_timer();
        self.auto_title.set(self.path.borrow().is_none() && text.is_empty());
        self.disk.set(self.path.borrow().is_some().then(|| hash(text)));
        self.set_conflict(false);
        self.watch();
        let body = self.show_header(text);
        let (lines, sources) = markdown::parse(&body);
        self.sources.replace(sources);
        self.set_lines(&lines, 0);
        let lines = share_lines(&[], self.lines());
        // Compare against our own rendering, so that merely opening a note
        // never rewrites it.
        self.saved.replace(self.file_text(&lines));
        self.history.replace(vec![Snapshot { lines, cursor: 0 }]);
        self.position.set(0);
        self.show_title();
        self.cursor_moved();
    }

    /// Takes the title from a file's text, and returns the rest.
    fn show_header(&self, text: &str) -> String {
        let (header, body) = markdown::split_header(text);
        // A heading above front matter would break it, so leave such files be.
        let fixed = header.is_none() && body.starts_with("---\n");
        self.title_button.set_can_target(!fixed);
        self.title_button.set_focusable(!fixed);
        self.header.replace(header);
        body
    }

    fn file_text(&self, lines: &[Rc<Line>]) -> String {
        let body = markdown::serialize(lines, &self.sources.borrow());
        markdown::join_header(self.header.borrow().as_ref(), &body)
    }

    /// The note as it would be saved now.
    fn current_text(&self) -> String {
        self.commit();
        self.file_text(&self.history.borrow()[self.position.get()].lines)
    }

    // ---- Changes by other programs ----

    /// Notices when another program changes the open file.
    fn watch(self: &Rc<Self>) {
        if let Some(timer) = self.settle_timer.take() {
            timer.remove();
        }
        if let Some(old) = self.monitor.take() {
            old.cancel();
        }
        let Some(path) = self.path.borrow().clone() else { return };
        // Without a monitor, changes are still found before saving.
        let monitor = gio::File::for_path(path)
            .monitor_file(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE);
        let Ok(monitor) = monitor else { return };
        let this = Rc::downgrade(self);
        monitor.connect_changed(move |_, _, _, _| with(&this, Self::check_disk_soon));
        self.monitor.replace(Some(monitor));
    }

    fn check_disk_soon(self: &Rc<Self>) {
        self.run_later(|e| &e.settle_timer, SETTLE_DELAY, |e| {
            // A note that was left is loaded again when it is next opened.
            if e.view.is_mapped() {
                e.check_disk();
            }
        });
    }

    /// Loads the file if another program changed it, or asks what to do if
    /// there are unsaved changes here too.
    pub fn check_disk(self: &Rc<Self>) {
        // Checked again once the new title is in.
        if self.is_renaming() {
            return;
        }
        let Some(path) = self.path.borrow().clone() else { return };
        // If it can't be read, saving will say so.
        let Ok(found) = store::load_if_exists(&path) else { return };
        let on_disk = found.as_deref().map(hash);
        let Some(found) = found.filter(|_| on_disk != self.disk.get()) else {
            // Back to the version that was edited here, or gone.
            if self.disk.replace(on_disk) != on_disk {
                (self.on_message)("This note was deleted outside Notebook");
            }
            if self.set_conflict(false) {
                self.schedule_save();
            }
            return;
        };
        let mine = self.current_text();
        if found == mine {
            self.disk.set(on_disk);
            self.saved.replace(mine);
            self.set_conflict(false);
        } else if mine == *self.saved.borrow() {
            self.reload(&found);
        } else {
            self.set_conflict(true);
        }
    }

    /// Shows a new version of the open file, as a step that can be undone.
    fn reload(self: &Rc<Self>, text: &str) {
        self.finish_rename(false);
        self.cancel_timer();
        self.cancel_title_timer();
        let before = self.current_text();
        let old = self.history.borrow()[self.position.get()].lines.clone();
        let cursor = self.cursor();
        let (line, column) = (cursor.line(), cursor.line_offset());
        let scrolled = self.view.vadjustment().is_some_and(|a| a.value() > 0.0);
        let top = self.view.line_at_y(self.view.visible_rect().y()).0.line();

        self.auto_title.set(false);
        let body = self.show_header(text);
        let (lines, sources) = markdown::parse(&body);
        // Older steps still need theirs.
        self.sources.borrow_mut().extend(sources);
        self.set_lines(&lines, 0);
        let new = self.lines();
        let follow = |line: i32| follow_line(&old, &new, line as usize) as i32;
        let mut at = self.line_start(follow(line));
        at.forward_chars(column.min(self.line_end(at.line()).line_offset()));
        self.buffer.place_cursor(&at);
        if scrolled {
            self.buffer.move_mark(&self.top, &self.line_start(follow(top)));
            self.view.scroll_to_mark(&self.top, 0.0, true, 0.0, 0.0);
        }

        let after = self.current_text();
        let changed = after != before;
        self.saved.replace(after);
        self.disk.set(Some(hash(text)));
        self.set_conflict(false);
        self.show_title();
        self.cursor_moved();
        if changed {
            (self.on_message)("Note updated from disk");
        }
    }

    /// Shows or hides the choice between versions. Returns whether it was shown.
    fn set_conflict(&self, conflict: bool) -> bool {
        let before = self.conflict_bar.reveals_child();
        self.conflict_bar.set_reveal_child(conflict);
        if conflict && !before {
            self.view.announce(CONFLICT, gtk::AccessibleAnnouncementPriority::Medium);
        }
        before
    }

    /// Settles a conflict. The version not chosen goes to the trash.
    pub fn resolve(self: &Rc<Self>, keep_mine: bool) -> Result<(), SaveError> {
        self.settle_title();
        let Some(path) = self.path.borrow().clone() else { return self.write() };
        let Some(found) = store::load_if_exists(&path)? else {
            // Deleted by now, so there is no choice left to make.
            self.check_disk();
            return if keep_mine { self.write() } else { Err(SaveError::Conflict) };
        };
        let mine = self.current_text();
        if !keep_mine {
            if mine != found && mine != *self.saved.borrow() {
                store::trash_copy(&path, &mine)?;
            }
            self.reload(&found);
            return Ok(());
        }
        if mine != found && Some(hash(&found)) != self.disk.get() {
            store::trash_copy(&path, &found)?;
        }
        // Writing checks again, in case the file changed once more meanwhile.
        self.disk.set(Some(hash(&found)));
        self.saved.replace(found);
        self.write()?;
        self.set_conflict(false);
        Ok(())
    }

    // ---- Saving ----

    /// Uses the title as entered so far, or as it follows from the text.
    fn settle_title(&self) {
        self.finish_rename(true);
        self.cancel_title_timer();
        self.fix_title();
    }

    /// Settles the title and writes the note if it changed.
    pub fn save(self: &Rc<Self>) -> Result<(), SaveError> {
        self.settle_title();
        self.write()
    }

    /// Writes the note if it changed. On failure it stays marked as unsaved.
    fn write(self: &Rc<Self>) -> Result<(), SaveError> {
        self.cancel_timer();
        let text = self.current_text();
        if text == *self.saved.borrow() {
            return Ok(());
        }
        let path = self.path.borrow().clone();
        match path {
            Some(path) => {
                // Never overwrite what another program wrote.
                let found = store::load_if_exists(&path)?;
                let changed = found.as_deref().is_some_and(|f| Some(hash(f)) != self.disk.get());
                if changed && found.as_ref() != Some(&text) {
                    self.set_conflict(true);
                    return Err(SaveError::Conflict);
                }
                store::save(&path, &text)?;
            }
            None => {
                let path = self.store.create(&text)?;
                self.path.replace(Some(path));
                self.watch();
            }
        }
        self.disk.set(Some(hash(&text)));
        self.set_conflict(false);
        self.saved.replace(text);
        Ok(())
    }

    /// Saves without waiting for the timer, if there is anything to save.
    pub fn save_pending(self: &Rc<Self>) {
        if self.unsaved_since.get().is_some() || self.title_timer.borrow().is_some() {
            self.report(self.save());
        }
    }

    fn autosave(self: &Rc<Self>) {
        self.report(self.write());
        if self.conflict_bar.reveals_child() {
            // Undoing all changes here leaves nothing to choose between.
            self.check_disk();
        }
    }

    /// Conflicts have their own bar.
    fn report(&self, saved: Result<(), SaveError>) {
        if let Err(SaveError::Io(error)) = saved {
            (self.on_message)(&format!("Couldn’t save note: {error}"));
        }
    }

    fn cancel_title_timer(&self) {
        if let Some(timer) = self.title_timer.take() {
            timer.remove();
        }
    }

    fn cancel_timer(&self) {
        if let Some(timer) = self.save_timer.take() {
            timer.remove();
        }
        self.unsaved_since.set(None);
    }

    fn schedule_save(self: &Rc<Self>) {
        let since = self.unsaved_since.get().unwrap_or_else(Instant::now);
        self.unsaved_since.set(Some(since));
        let delay = SAVE_DELAY.min(MAX_SAVE_DELAY.saturating_sub(since.elapsed()));
        self.run_later(|e| &e.save_timer, delay, Self::autosave);

        self.cancel_title_timer();
        if self.auto_title.get() {
            self.run_later(|e| &e.title_timer, TITLE_DELAY, |e| {
                e.fix_title();
                e.autosave();
            });
        }
    }

    /// Shows the toolbar when a note opens, and when the mouse, a finger or the
    /// keyboard focus gets near it.
    fn connect_toolbar(self: &Rc<Self>, layout: &adw::ToolbarView) {
        let this = Rc::downgrade(self);
        self.page.connect_showing(move |_| with(&this, |e| e.show_toolbar()));

        let motion = gtk::EventControllerMotion::new();
        let this = Rc::downgrade(self);
        motion.connect_enter(move |motion, x, y| {
            with(&this, |e| e.pointer_moved(x, height_below(motion, y)));
        });
        let this = Rc::downgrade(self);
        motion.connect_motion(move |motion, x, y| {
            with(&this, |e| e.pointer_moved(x, height_below(motion, y)));
        });
        let this = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            with(&this, |e| {
                e.pointer.set(None);
                e.hide_toolbar_later();
            });
        });
        layout.add_controller(motion);

        // Touch screens send no motion.
        let press = gtk::GestureClick::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .touch_only(true)
            .build();
        let this = Rc::downgrade(self);
        press.connect_pressed(move |press, _, _, y| {
            if height_below(press, y) <= TOOLBAR_REACH {
                with(&this, |e| e.show_toolbar());
            }
        });
        layout.add_controller(press);

        let focus = gtk::EventControllerFocus::new();
        let this = Rc::downgrade(self);
        focus.connect_contains_focus_notify(move |_| with(&this, |e| e.show_toolbar()));
        self.toolbar.add_controller(focus);

        // Typing means the mouse was only left there.
        let this = Rc::downgrade(self);
        self.buffer.connect_changed(move |_| {
            with(&this, |e| {
                if e.toolbar_timer.borrow().is_none() {
                    e.hide_toolbar_later();
                }
            });
        });
    }

    /// The mouse is now this far from the left and the bottom of the page.
    fn pointer_moved(self: &Rc<Self>, x: f64, below: f64) {
        // GTK also reports a mouse at rest when something under it changes.
        if self.pointer.replace(Some((x, below))) == Some((x, below)) {
            return;
        }
        if below > TOOLBAR_REACH {
            return;
        }
        self.show_toolbar();
        if below <= f64::from(self.toolbar.height())
            && let Some(timer) = self.toolbar_timer.take()
        {
            timer.remove();
        }
    }

    fn show_toolbar(self: &Rc<Self>) {
        self.page.remove_css_class("toolbar-away");
        self.toolbar.set_can_target(true);
        self.hide_toolbar_later();
    }

    fn hide_toolbar_later(self: &Rc<Self>) {
        if !self.toolbar.can_target() {
            return;
        }
        self.run_later(|e| &e.toolbar_timer, TOOLBAR_DELAY, |e| {
            if e.toolbar.focus_child().is_none() {
                e.page.add_css_class("toolbar-away");
                // Its buttons can't be pressed unseen.
                e.toolbar.set_can_target(false);
            }
        });
    }

    /// Calls `run` after a delay, instead of what this timer was to do before.
    fn run_later(
        self: &Rc<Self>,
        timer: fn(&Self) -> &RefCell<Option<glib::SourceId>>,
        delay: Duration,
        run: fn(&Rc<Self>),
    ) {
        let this = Rc::downgrade(self);
        let new = glib::timeout_add_local_once(delay, move || {
            with(&this, |e| {
                timer(e).take();
                run(e);
            });
        });
        if let Some(old) = timer(self).replace(Some(new)) {
            old.remove();
        }
    }

    // ---- Buffer <-> lines ----

    fn line_start(&self, line: i32) -> gtk::TextIter {
        self.buffer.iter_at_line(line).unwrap_or_else(|| self.buffer.end_iter())
    }

    fn line_end(&self, line: i32) -> gtk::TextIter {
        let mut end = self.line_start(line);
        if !end.ends_line() {
            end.forward_to_line_end();
        }
        end
    }

    fn line_text(&self, line: i32) -> String {
        self.buffer.text(&self.line_start(line), &self.line_end(line), true).into()
    }

    /// What every line is. Kept until the text or a prefix changes, as every key
    /// press needs it several times.
    fn items(&self) -> Rc<[Item]> {
        let items = self.items.borrow().clone().unwrap_or_else(|| self.read_items().into());
        debug_assert_eq!(*items, *self.read_items(), "outdated");
        self.items.replace(Some(items.clone()));
        items
    }

    fn read_items(&self) -> Vec<Item> {
        let texts: Vec<String> =
            (0..self.buffer.line_count()).map(|line| self.line_text(line)).collect();
        let fenced = markdown::fences(&texts);
        let item = |(line, (text, fenced)): (i32, (&String, bool))| {
            let plain = Item { ends_list: markdown::ends_list(text), fenced, ..PLAIN };
            if fenced {
                return plain;
            }
            match classify(text) {
                PLAIN if may_be_prefix(text) => self.tagged_item(line).unwrap_or(plain),
                PLAIN => plain,
                item => item,
            }
        };
        (0..).zip(texts.iter().zip(fenced)).map(item).collect()
    }

    /// What a line is, going by the text tagged as its prefix.
    fn tagged_item(&self, line: i32) -> Option<Item> {
        let start = self.line_start(line);
        if !start.has_tag(&self.tags.prefix) {
            return None;
        }
        let mut end = start;
        end.forward_to_tag_toggle(Some(&self.tags.prefix));
        read_prefix(&self.buffer.text(&start, &end, true))
    }

    /// Inserts a prefix, and moves `at` behind it.
    fn insert_prefix(&self, at: &mut gtk::TextIter, kind: Kind, level: u8) {
        let start = at.offset();
        self.buffer.insert(at, &prefix(kind, level));
        self.buffer.apply_tag(&self.tags.prefix, &self.buffer.iter_at_offset(start), at);
    }

    fn style_at(&self, at: &gtk::TextIter) -> Style {
        Style {
            bold: at.has_tag(&self.tags.bold),
            italic: at.has_tag(&self.tags.italic),
            underline: at.has_tag(&self.tags.underline),
        }
    }

    fn lines(&self) -> Vec<Line> {
        let mut lines = Vec::new();
        // Looking for one from every line would search most of the note each time.
        let mut toggle = self.buffer.start_iter();
        for (i, &Item { kind, level, skip, .. }) in self.items().iter().enumerate() {
            let mut at = self.line_start(i as i32);
            at.forward_chars(skip);
            let end = self.line_end(i as i32);
            let mut spans: Vec<Span> = Vec::new();
            while at < end {
                let (style, link) = (self.style_at(&at), self.link_at(&at));
                if toggle <= at {
                    toggle = at;
                    toggle.forward_to_tag_toggle(None::<&gtk::TextTag>);
                }
                let next = toggle.min(end);
                let text = self.buffer.text(&at, &next, true);
                match spans.last_mut() {
                    Some(span) if span.style == style && span.link == link => {
                        span.text.push_str(&text);
                    }
                    _ => spans.push(Span { text: text.into(), style, link }),
                }
                at = next;
            }
            // The undo history keeps many of these.
            spans.shrink_to_fit();
            lines.push(Line { kind, level, spans });
        }
        lines
    }

    fn set_lines(self: &Rc<Self>, lines: &[impl Borrow<Line>], cursor: i32) {
        // It is about text that is about to go.
        if let Some(LinkDialog { dialog, .. }) = self.link_dialog.take() {
            dialog.force_close();
        }
        for item in self.checking.take() {
            self.buffer.delete_mark(&item.mark);
        }
        self.busy.set(true);
        self.buffer.set_text("");
        let mut end = self.buffer.end_iter();
        for (i, line) in lines.iter().map(Borrow::borrow).enumerate() {
            if i > 0 {
                self.buffer.insert(&mut end, "\n");
            }
            self.insert_prefix(&mut end, line.kind, line.level);
            for span in &line.spans {
                let start = end.offset();
                self.buffer.insert(&mut end, &span.text);
                let start = self.buffer.iter_at_offset(start);
                self.apply_style(&start, &end, span.style);
                self.set_link(&start, &end, span.link.as_deref());
            }
        }
        self.buffer.place_cursor(&self.buffer.iter_at_offset(cursor));
        self.busy.set(false);
        // Lists keep the numbers they were loaded with.
        self.starts.replace(lines.iter().map(Borrow::borrow).filter_map(number).collect());
        self.normalize();
        // All text is new, so there is nothing to fade from.
        self.step_focus(FADE_STEPS);
    }

    fn set_tag(&self, tag: &gtk::TextTag, start: &gtk::TextIter, end: &gtk::TextIter, on: bool) {
        // Only touch tags that are wrong: every change re-lays out the line.
        if start == end {
            return;
        }
        let mut toggle = *start;
        let uniform = !toggle.forward_to_tag_toggle(Some(tag)) || toggle >= *end;
        if uniform && start.has_tag(tag) == on {
            return;
        }
        if on {
            self.buffer.apply_tag(tag, start, end);
        } else {
            self.buffer.remove_tag(tag, start, end);
        }
    }

    fn apply_style(&self, start: &gtk::TextIter, end: &gtk::TextIter, style: Style) {
        self.set_tag(&self.tags.bold, start, end, style.bold);
        self.set_tag(&self.tags.italic, start, end, style.italic);
        self.set_tag(&self.tags.underline, start, end, style.underline);
    }

    // ---- Reacting to edits ----

    /// The part of a list prefix that text inserted here would push away.
    /// Breaking the line in front of a prefix is fine, though.
    fn split_prefix(&self, at: &gtk::TextIter, text: &str) -> String {
        let skip = self.items()[at.line() as usize].skip;
        let offset = at.line_offset();
        if offset >= skip || (offset == 0 && text.contains('\n')) {
            return String::new();
        }
        let mut end = *at;
        end.forward_chars(skip - offset);
        self.buffer.text(at, &end, true).into()
    }

    fn after_insert(&self, end: &gtk::TextIter, text: &str) {
        let mut start = *end;
        start.backward_chars(text.chars().count() as i32);
        self.apply_style(&start, end, self.style.get());
        // Only text typed inside of a link becomes part of it.
        let mut before = start;
        before.backward_char();
        let link = self.link_at(end).filter(|link| self.link_at(&before).as_ref() == Some(link));
        self.set_link(&start, end, link.as_deref());
        self.set_tag(&self.tags.prefix, &start, end, false);
        if text.contains('\n') {
            let pasted = text.lines().filter_map(|l| markdown::number_prefix(l)).map(|(n, _)| n);
            self.starts.borrow_mut().extend(pasted);
        }
        self.inserted.replace(text.to_string());

        // Move the rest of a split prefix back in front of the new text.
        let displaced = self.displaced.take();
        if !displaced.is_empty() {
            let at = start.offset();
            let (mut from, mut to) = (*end, *end);
            to.forward_chars(displaced.chars().count() as i32);
            self.busy.set(true);
            self.buffer.delete(&mut from, &mut to);
            let mut start = self.buffer.iter_at_offset(at);
            self.buffer.insert(&mut start, &displaced);
            self.apply_style(&self.buffer.iter_at_offset(at), &start, Style::default());
            self.set_tag(&self.tags.prefix, &self.buffer.iter_at_offset(at), &start, true);
            self.busy.set(false);
        }
    }

    /// How much of a list prefix is left mid-line after this range is deleted.
    /// Joining a list item to the previous line should drop its prefix.
    fn leftover_prefix(&self, start: &gtk::TextIter, end: &gtk::TextIter) -> i32 {
        if start.line() == end.line() || start.line_offset() == 0 {
            return 0;
        }
        let skip = self.items()[end.line() as usize].skip;
        (skip - end.line_offset()).max(0)
    }

    fn cursor(&self) -> gtk::TextIter {
        self.buffer.iter_at_mark(&self.buffer.get_insert())
    }

    fn cursor_moved(self: &Rc<Self>) {
        let mut at = self.cursor();
        let skip = self.items()[at.line() as usize].skip;
        if at.line_offset() > skip {
            at.backward_char();
        }
        self.style.set(self.style_at(&at));
        self.sync_buttons();
        self.sync_focus();
    }

    fn sync_buttons(&self) {
        let style = self.selection_style().unwrap_or(self.style.get());
        for (format, button) in &self.format_buttons {
            button.set_active(style.get(*format));
        }
        let kind = self.items()[self.cursor().line() as usize].kind;
        for (list, button) in &self.list_buttons {
            button.set_active(list.matches(kind));
        }
        let selected = self.buffer.selection_bounds();
        let link = selected.map_or_else(|| self.link_at_cursor(), |(start, _)| Some(start));
        self.link_button.set_active(link.is_some_and(|at| at.has_tag(&self.tags.link)));
    }

    /// Repairs the buffer after an edit. Runs once per user action.
    fn normalize(self: &Rc<Self>) {
        if self.busy.replace(true) {
            return;
        }
        let inserted = self.inserted.take();
        if inserted.contains('\n') {
            self.fix_title();
        }
        if inserted == "\n" {
            self.continue_list();
        } else if inserted == " " {
            self.start_list();
        } else if inserted.ends_with(')') {
            self.convert_link();
        }
        self.arrange();
        let mut checklist = false;
        let items = self.items();
        // Most notes have no nested items, and no traces of any.
        let nested = items.iter().any(|item| item.level > 0);
        let nested = self.nested.replace(nested) || nested;
        for (i, &Item { kind, level, skip, .. }) in items.iter().enumerate() {
            let (start, end) = (self.line_start(i as i32), self.line_end(i as i32));
            // Include the line break, so that empty lines get the right height.
            let mut whole = end;
            whole.forward_char();
            let mut content = start;
            content.forward_chars(skip);
            let is_check = matches!(kind, Kind::Check(_));
            let mark = if level > 0 { mark_of(&start) } else { start };
            let mut check = mark;
            if is_check {
                check.forward_char();
            }
            self.set_tag(&self.tags.check, &start, &mark, false);
            self.set_tag(&self.tags.check, &mark, &check, true);
            self.set_tag(&self.tags.check, &check, &whole, false);
            // Nested items are placed relative to the outermost one.
            if level == 0 {
                checklist = is_check;
            }
            self.set_tag(&self.tags.list, &start, &whole, skip > 0);
            self.set_tag(&self.tags.checklist, &start, &whole, skip > 0 && checklist);
            if nested {
                self.set_tag(&self.tags.prefix, &start, &content, true);
                self.set_tag(&self.tags.prefix, &content, &whole, false);
                self.set_level_tag(&start, &whole, level, is_check);
            }
            // Neither list marks nor line breaks are part of links.
            for (from, to) in [(&start, &content), (&end, &whole)] {
                let mut toggle = *from;
                let linked = from.has_tag(&self.tags.link)
                    || (toggle.forward_to_tag_toggle(Some(&self.tags.link)) && toggle < *to);
                if linked && from < to {
                    self.set_link(from, to, None);
                }
            }
            self.set_tag(&self.tags.done, &start, &content, false);
            self.set_tag(&self.tags.done, &content, &end, kind == Kind::Check(true));
        }
        self.busy.set(false);
        self.sync_buttons();
        self.sync_focus();
    }

    /// Tags a line with the indentation of its level, instead of any other.
    fn set_level_tag(&self, start: &gtk::TextIter, end: &gtk::TextIter, level: u8, check: bool) {
        let wanted = level.checked_sub(1).map(|i| &self.tags.nested[usize::from(i)]);
        let wanted = wanted.map(|[for_check, other]| if check { for_check } else { other });
        for tag in start.tags() {
            if Some(&tag) != wanted && self.tags.nested.iter().flatten().any(|t| *t == tag) {
                self.buffer.remove_tag(&tag, start, end);
            }
        }
        if let Some(tag) = wanted {
            self.set_tag(tag, start, end, true);
        }
    }

    /// After Enter: give the new line a prefix. If the item was left empty, go
    /// up a level instead, or end the list.
    fn continue_list(&self) {
        let line = self.cursor().line();
        if line == 0 {
            return;
        }
        let items = self.items();
        let Item { kind, level, skip, .. } = items[line as usize - 1];
        if skip == 0 || items[line as usize].skip > 0 {
            return;
        }
        let next = |kind| match kind {
            Kind::Number(n) => Kind::Number(n.saturating_add(1)),
            Kind::Check(_) => Kind::Check(false),
            kind => kind,
        };
        let empty = self.line_text(line - 1).chars().count() as i32 == skip;
        if empty && self.line_text(line).is_empty() {
            self.buffer.delete(&mut self.line_start(line - 1), &mut self.line_start(line));
            let mut above = items[..line as usize - 1].iter().rev();
            if let Some(parent) = above.find(|item| item.skip > 0 && item.level < level) {
                let mut start = self.line_start(line - 1);
                self.insert_prefix(&mut start, next(parent.kind), parent.level);
            }
            return;
        }
        self.insert_prefix(&mut self.line_start(line), next(kind), level);
    }

    /// After a space: turn a typed "- ", "[] " or "1. " into a list.
    fn start_list(&self) {
        let cursor = self.cursor();
        let line = cursor.line();
        let typed: String = self.buffer.text(&self.line_start(line), &cursor, true).into();
        let item = self.items()[line as usize];
        // Bullets can turn into checkboxes, and tabs before a mark nest it.
        let (level, mark) = if item.kind == Kind::Bullet {
            (item.level, typed.chars().skip(item.skip as usize).collect())
        } else {
            let mark = typed.trim_start_matches('\t');
            ((typed.len() - mark.len()).min(markdown::MAX_LEVEL.into()) as u8, mark.to_string())
        };
        let kind = match mark.as_str() {
            "- " | "* " | "+ " if item.skip == 0 => Kind::Bullet,
            "[] " | "[ ] " if matches!(item.kind, Kind::Plain | Kind::Bullet) => Kind::Check(false),
            "[x] " if matches!(item.kind, Kind::Plain | Kind::Bullet) => Kind::Check(true),
            _ => match markdown::number_prefix(&mark) {
                Some((n, len)) if len == mark.len() && item.kind != Kind::Bullet => {
                    self.starts.borrow_mut().insert(n);
                    if level == 0 {
                        return;
                    }
                    Kind::Number(n)
                }
                _ => return,
            },
        };
        if item.fenced {
            return;
        }
        // One undo brings back the literal text.
        self.commit();
        let mut start = self.line_start(line);
        self.buffer.delete(&mut start, &mut self.cursor());
        self.insert_prefix(&mut start, kind, level);
    }

    /// Keeps items at most one level below the one above them, and numbers
    /// counting up.
    fn arrange(&self) {
        // The number of the last item of each level.
        let mut previous: Vec<Option<u32>> = Vec::new();
        let mut starts = HashSet::new();
        let mut limit = 0;
        // Items that move up take those nested in them along.
        let mut moved: Option<(u8, u8)> = None;
        for (line, item) in (0..).zip(self.items().iter().copied()) {
            if item.kind == Kind::Plain {
                previous.clear();
                if item.ends_list {
                    (limit, moved) = (0, None);
                }
                continue;
            }
            moved = moved.filter(|(from, _)| item.level >= *from);
            let mut level = item.level - moved.map_or(0, |(_, by)| by);
            if level > limit {
                level = limit;
                moved = Some((item.level, item.level - level));
            }
            limit = (level + 1).min(markdown::MAX_LEVEL);

            let depth = usize::from(level);
            previous.resize(depth + 1, None);
            let mut kind = item.kind;
            if let Kind::Number(n) = item.kind {
                let wanted = match previous[depth] {
                    Some(p) => p + 1,
                    None if self.starts.borrow().contains(&n) => n,
                    None => 1,
                };
                if previous[depth].is_none() {
                    starts.insert(wanted);
                }
                kind = Kind::Number(wanted);
                previous[depth] = Some(wanted);
            } else {
                previous[depth] = None;
            }
            // Deleting a tab leaves the mark of another level.
            if (kind, level) != (item.kind, item.level) || !item.exact {
                self.set_prefix(line, item.skip, kind, level);
            }
        }
        self.starts.replace(starts);
    }

    fn set_prefix(&self, line: i32, skip: i32, kind: Kind, level: u8) {
        let mut start = self.line_start(line);
        // Keep grayed out lines as they are, or they would fade out anew.
        let unfocused = start.has_tag(&self.tags.unfocused);
        let mut end = start;
        end.forward_chars(skip);
        self.buffer.delete(&mut start, &mut end);
        self.insert_prefix(&mut start, kind, level);
        // Inserted text can pick up styling from the text around it.
        self.apply_style(&self.line_start(line), &start, Style::default());
        self.set_tag(&self.tags.unfocused, &self.line_start(line), &start, unfocused);
    }

    /// Backspace in a prefix moves the item up a level, or ends the list.
    fn remove_prefix_at_cursor(self: &Rc<Self>) -> bool {
        let cursor = self.cursor();
        let Item { level, skip, .. } = self.items()[cursor.line() as usize];
        let offset = cursor.line_offset();
        if self.buffer.has_selection() || offset == 0 || offset > skip {
            return false;
        }
        if level > 0 {
            self.nest(false);
        } else {
            self.edit(|| self.set_prefix(cursor.line(), skip, Kind::Plain, 0));
        }
        true
    }

    // ---- Commands ----

    /// Runs a programmatic change as one undo step.
    fn edit(self: &Rc<Self>, change: impl FnOnce()) {
        self.commit();
        self.busy.set(true);
        change();
        self.busy.set(false);
        self.normalize();
        self.commit();
        self.schedule_save();
    }

    /// The style shared by all selected text, or None without a selection.
    fn selection_style(&self) -> Option<Style> {
        let (start, end) = self.buffer.selection_bounds()?;
        let items = self.items();
        let mut all: Option<Style> = None;
        let mut at = start;
        while at < end {
            if at.line_offset() >= items[at.line() as usize].skip && !at.ends_line() {
                let style = self.style_at(&at);
                let shared = all.unwrap_or(style);
                all = Some(Style {
                    bold: shared.bold && style.bold,
                    italic: shared.italic && style.italic,
                    underline: shared.underline && style.underline,
                });
                if all == Some(Style::default()) {
                    break;
                }
            }
            at.forward_char();
        }
        Some(all.unwrap_or_default())
    }

    pub fn toggle_format(self: &Rc<Self>, format: Attr) {
        let mut style = self.selection_style().unwrap_or(self.style.get());
        let tag = match format {
            Attr::Bold => &self.tags.bold,
            Attr::Italic => &self.tags.italic,
            Attr::Underline => &self.tags.underline,
        };
        let on = !style.get(format);
        style.set(format, on);
        if let Some((start, end)) = self.buffer.selection_bounds() {
            self.edit(|| self.set_tag(tag, &start, &end, on));
        }
        self.style.set(style);
        self.sync_buttons();
    }

    /// The first and last line of the selection, or those of the cursor.
    fn selected_lines(&self) -> (i32, i32) {
        match self.buffer.selection_bounds() {
            // A selection ending at the start of a line does not include it.
            Some((start, end)) if end.starts_line() => (start.line(), end.line() - 1),
            Some((start, end)) => (start.line(), end.line()),
            None => (self.cursor().line(), self.cursor().line()),
        }
    }

    /// Moves the selected list items, and those nested in them, one level down
    /// or up as far as possible. Returns whether there are any.
    pub fn nest(self: &Rc<Self>, deeper: bool) -> bool {
        let (first, last) = self.selected_lines();
        let items = self.items();
        if items[first as usize..=last as usize].iter().all(|item| item.skip == 0) {
            return false;
        }
        let mut changes = Vec::new();
        let mut limit = 0;
        // The level of the item whose nested items are moving along.
        let mut parent: Option<u8> = None;
        for (line, item) in (0..).zip(items.iter()) {
            if item.kind == Kind::Plain {
                if item.ends_list {
                    (limit, parent) = (0, None);
                }
                continue;
            }
            parent = parent.filter(|parent| item.level > *parent);
            let mut level = item.level;
            let selected = (first..=last).contains(&line);
            if parent.is_some() || (selected && (deeper || level > 0)) {
                parent = parent.or(Some(level));
                level = if deeper { level + 1 } else { level - 1 };
                changes.push((line, *item, level));
            }
            // All or nothing, so that items stay together.
            if level > limit {
                return true;
            }
            limit = (level + 1).min(markdown::MAX_LEVEL);
        }
        if !changes.is_empty() {
            self.edit(|| {
                for (line, item, level) in changes {
                    let kind = match item.kind {
                        // Counted anew, unless there are others above.
                        Kind::Number(_) if deeper => Kind::Number(1),
                        kind => kind,
                    };
                    self.set_prefix(line, item.skip, kind, level);
                }
            });
        }
        true
    }

    pub fn toggle_list(self: &Rc<Self>, list: List) {
        let (first, last) = self.selected_lines();
        let items = self.items();
        let selected = &items[first as usize..=last as usize];
        let remove = selected.iter().all(|item| list.matches(item.kind));
        self.edit(|| {
            for (line, item) in (first..).zip(selected) {
                let kind = match list {
                    _ if remove => Kind::Plain,
                    _ if list.matches(item.kind) => continue,
                    List::Check => Kind::Check(false),
                    List::Bullet => Kind::Bullet,
                    List::Number => Kind::Number(1),
                };
                self.set_prefix(line, item.skip, kind, if remove { 0 } else { item.level });
            }
        });
    }

    pub fn toggle_check_at_cursor(self: &Rc<Self>) {
        self.toggle_check(self.cursor().line());
    }

    fn toggle_check(self: &Rc<Self>, line: i32) {
        let Kind::Check(done) = self.items()[line as usize].kind else { return };
        self.edit(|| {
            // Deleting moves a cursor next to the box, so put it back after.
            let mut start = mark_of(&self.line_start(line));
            let cursor = self.cursor().offset();
            let mut end = start;
            end.forward_char();
            let unfocused = start.has_tag(&self.tags.unfocused);
            self.buffer.delete(&mut start, &mut end);
            self.buffer.insert(&mut start, if done { "☐" } else { "☑" });
            // Keep grayed out lines as they are, or they would fade out anew.
            self.set_tag(&self.tags.unfocused, &self.line_start(line), &start, unfocused);
            self.set_tag(&self.tags.prefix, &self.line_start(line), &start, true);
            if !self.buffer.has_selection() {
                self.buffer.place_cursor(&self.buffer.iter_at_offset(cursor));
            }
        });
        self.fade_check(line, !done);
    }

    fn checkbox_at(&self, x: f64, y: f64) -> Option<i32> {
        let (x, y) =
            self.view.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
        let (at, _) = self.view.line_at_y(y);
        // Forgive clicks that just miss the box.
        let area = self.view.check_area(&at)?.inset_r(-2.0, -2.0);
        area.contains_point(&graphene::Point::new(x as f32, y as f32)).then(|| at.line())
    }

    // ---- Undo ----

    /// Records the current state if it differs from the last recorded one.
    fn commit(&self) {
        let lines = self.lines();
        let mut history = self.history.borrow_mut();
        let position = self.position.get();
        let previous = history.get(position).map_or(&[][..], |s| &s.lines);
        if previous.iter().map(|line| &**line).eq(&lines) {
            return;
        }
        let lines = share_lines(previous, lines);
        history.truncate(position + 1);
        history.push(Snapshot { lines, cursor: self.cursor().offset() });
        if history.len() > MAX_HISTORY {
            history.remove(0);
        }
        self.position.set(history.len() - 1);
    }

    pub fn undo(self: &Rc<Self>) {
        self.commit();
        self.go_to(self.position.get().checked_sub(1));
    }

    pub fn redo(self: &Rc<Self>) {
        self.commit();
        self.go_to(Some(self.position.get() + 1));
    }

    /// Drops all undo steps, which opening a note does anyway.
    pub fn forget_history(&self) {
        let current = self.history.borrow_mut().swap_remove(self.position.take());
        self.history.replace(vec![current]);
    }

    fn go_to(self: &Rc<Self>, position: Option<usize>) {
        let Some(position) = position else { return };
        {
            let history = self.history.borrow();
            let Some(snapshot) = history.get(position) else { return };
            self.set_lines(&snapshot.lines, snapshot.cursor);
        }
        self.position.set(position);
        self.cursor_moved();
        self.view.scroll_mark_onscreen(&self.buffer.get_insert());
        self.schedule_save();
    }
}

/// The mark of the line starting at `start`, which is behind any tabs.
pub fn mark_of(start: &gtk::TextIter) -> gtk::TextIter {
    let mut at = *start;
    while at.char() == '\t' {
        at.forward_char();
    }
    at
}

impl List {
    fn matches(self, kind: Kind) -> bool {
        matches!(
            (self, kind),
            (List::Check, Kind::Check(_))
                | (List::Bullet, Kind::Bullet)
                | (List::Number, Kind::Number(_))
        )
    }
}

/// Reuses the previous lines before and after the edited part of a note.
fn share_lines(previous: &[Rc<Line>], lines: Vec<Line>) -> Vec<Rc<Line>> {
    let start = previous.iter().zip(&lines).take_while(|(old, new)| ***old == **new).count();
    let (old_end, new_end) = (previous.len(), lines.len());
    let end = previous[start..]
        .iter()
        .rev()
        .zip(lines[start..].iter().rev())
        .take_while(|(old, new)| ***old == **new)
        .count();
    let mut lines: Vec<_> = lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            if i < start {
                previous[i].clone()
            } else if i >= new_end - end {
                previous[old_end - (new_end - i)].clone()
            } else {
                Rc::new(line)
            }
        })
        .collect();
    // It took over the memory of the much larger lines.
    lines.shrink_to_fit();
    lines
}

fn number(line: &Line) -> Option<u32> {
    if let Kind::Number(n) = line.kind { Some(n) } else { None }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn follows_lines() {
        let parse = |text: &str| markdown::parse(text).0;
        let old: Vec<_> = parse("a\nb\nc\nd\n").into_iter().map(Rc::new).collect();
        for (new, line, expected) in [
            ("a\nb\nc\nd\n", 2, 2),
            ("new\na\nb\nc\nd\n", 2, 3),
            ("a\nb\nc\nd\nnew\n", 2, 2),
            ("c\nd\n", 3, 1),
            ("a\nb\nchanged\nd\n", 2, 2),
            ("other\n", 3, 0),
            ("", 3, 0),
        ] {
            assert_eq!(follow_line(&old, &parse(new), line), expected, "{new:?}");
        }
    }

    impl Editor {
        pub fn in_conflict(&self) -> bool {
            self.conflict_bar.reveals_child()
        }

        /// The address linked at each place where that changes, by offset.
        pub fn links(&self) -> Vec<(i32, Option<String>)> {
            let mut found = Vec::new();
            for offset in 0..self.buffer.char_count() {
                let link = self.link_at(&self.buffer.iter_at_offset(offset));
                let link = link.map(|link| link.to_string());
                if found.last().map_or(&None, |(_, last)| last) != &link {
                    found.push((offset, link));
                }
            }
            found
        }

        /// The heading, text and address in the link dialog.
        pub fn link_dialog(&self) -> Option<(String, String, String)> {
            let dialog = self.link_dialog.borrow();
            let LinkDialog { dialog, text, address } = dialog.as_ref()?;
            Some((dialog.heading()?.into(), text.text().into(), address.text().into()))
        }

        pub fn answer_link(&self, text: Option<&str>, address: &str, response: &str) {
            let (dialog, text_row, address_row) = {
                let dialog = self.link_dialog.borrow();
                let d = dialog.as_ref().expect("a link dialog");
                (d.dialog.clone(), d.text.clone(), d.address.clone())
            };
            if let Some(text) = text {
                text_row.set_text(text);
            }
            address_row.set_text(address);
            assert_eq!(dialog.is_response_enabled("apply"), !address.trim().is_empty());
            dialog.emit_by_name::<()>("response", &[&response]);
            dialog.force_close();
        }

        /// Uses the context menu as if this character was right-clicked.
        /// Returns the labels in it.
        pub fn menu(self: &Rc<Self>, offset: i32, run: Option<&str>) -> Vec<String> {
            let at = self.buffer.iter_at_offset(offset);
            let area = self.view.iter_location(&at);
            let (x, y) = self.view.buffer_to_window_coords(
                gtk::TextWindowType::Widget,
                area.x() + area.width() / 2,
                area.y() + area.height() / 2,
            );
            let hand = self.cursor_name(x.into(), y.into()) == "pointer";
            assert_eq!(hand, self.link_at(&at).is_some());
            self.prepare_menu(self.link_under(x.into(), y.into()));
            let menu = self.view.extra_menu().unwrap().item_link(0, "section").unwrap();
            if let Some(action) = run {
                self.view.activate_action(action, None).unwrap();
            }
            (0..menu.n_items())
                .map(|i| menu.item_attribute_value(i, "label", None).unwrap().get().unwrap())
                .collect()
        }

        pub fn link_color(&self) -> gdk::RGBA {
            self.tags.link.foreground_rgba().unwrap()
        }

        pub fn choose(&self, keep_mine: bool) {
            let button = if keep_mine { &self.keep_button } else { &self.disk_button };
            button.emit_clicked();
        }

        /// Leaves only the check before saving.
        pub fn stop_watching(&self) {
            self.monitor.take().unwrap().cancel();
        }

        /// Line and column.
        pub fn cursor_at(&self) -> (i32, i32) {
            (self.cursor().line(), self.cursor().line_offset())
        }

        pub fn type_text(&self, text: &str) {
            for c in text.chars() {
                self.view.emit_insert_at_cursor(&c.to_string());
            }
        }

        pub fn markdown(&self) -> String {
            self.file_text(&self.lines().into_iter().map(Rc::new).collect::<Vec<_>>())
        }

        pub fn title(&self) -> String {
            self.title_label.text().into()
        }

        pub fn title_width(&self) -> i32 {
            self.title_stack.width()
        }

        /// Clicks the title, if possible, and enters another without confirming.
        pub fn enter_title(&self, title: &str) {
            if self.title_button.can_target() {
                self.title_button.emit_clicked();
                self.title_entry.set_text(title);
            }
        }

        pub fn confirm_title(&self) {
            self.title_entry.emit_activate();
        }

        pub fn cancel_title(self: &Rc<Self>) {
            self.cancel_rename();
        }

        pub fn shown(&self) -> String {
            self.buffer.text(&self.buffer.start_iter(), &self.buffer.end_iter(), true).into()
        }

        /// Only the box itself reacts to clicks, and only on checklist lines.
        pub fn check_clicking(&self) {
            for (line, &Item { kind, .. }) in self.items().iter().enumerate() {
                let area = self.view.iter_location(&mark_of(&self.line_start(line as i32)));
                let (x, y) = self.view.buffer_to_window_coords(
                    gtk::TextWindowType::Widget,
                    area.x() + area.width() / 2,
                    area.y() + area.height() / 2,
                );
                let expected = matches!(kind, Kind::Check(_)).then_some(line as i32);
                assert_eq!(self.checkbox_at(x as f64, y as f64), expected);
                assert_eq!(self.checkbox_at(x as f64 + 40.0, y as f64), None);
            }
        }

        /// The lines that are grayed out. Panics if one is so only in part.
        pub fn unfocused(&self) -> Vec<i32> {
            let tag = &self.tags.unfocused;
            let mut lines = Vec::new();
            for line in 0..self.buffer.line_count() {
                let (mut at, end) = (self.line_start(line), self.line_end(line));
                let on = at.has_tag(tag);
                while at < end {
                    assert_eq!(at.has_tag(tag), on, "line {line}");
                    at.forward_char();
                }
                if on {
                    lines.push(line);
                }
            }
            lines
        }

        /// Checks or unchecks an item, like a click on its box.
        pub fn check(self: &Rc<Self>, line: i32) {
            self.toggle_check(line);
        }

        /// The shade of each item that is fading after being checked. Panics
        /// if the text does not show it.
        pub fn check_shades(&self) -> Vec<usize> {
            let shown = |at: &gtk::TextIter| {
                let has = |f: &CheckFade| at.has_tag(&f.focused) || at.has_tag(&f.unfocused);
                self.tags.check_fades.iter().position(has).map(|i| i + 1)
            };
            let mut all: Vec<_> = (0..self.buffer.line_count())
                .filter_map(|line| {
                    let mut last = self.line_end(line);
                    last.backward_char();
                    shown(&last)
                })
                .collect();
            let mut shades: Vec<_> = self.checking.borrow().iter().map(|c| c.shade).collect();
            all.sort();
            shades.sort();
            assert_eq!(all, shades);
            shades
        }

        pub fn fading(&self) -> bool {
            (0..self.buffer.line_count())
                .any(|line| (1..FADE_STEPS).contains(&self.shade(&self.line_start(line))))
        }

        pub fn is_placing(&self) -> bool {
            self.place_until.get().is_some()
        }

        /// The cursor is as tall in front of a mark as in the text after it.
        pub fn check_cursors(&self) {
            for (line, item) in (0..).zip(self.items().iter().copied()) {
                let vertical = |offset: i32| {
                    let mut at = self.line_start(line);
                    at.forward_chars(offset);
                    let area = self.view.cursor_locations(Some(&at)).0;
                    (area.y(), area.height())
                };
                for offset in 0..item.skip {
                    assert_eq!(vertical(offset), vertical(item.skip), "line {line} at {offset}");
                }
            }
        }

        /// The text after a checkbox starts where its wrapped lines do.
        pub fn check_gaps(&self) {
            let scale = f64::from(self.zoom()) / 100.0;
            for (line, &Item { kind, skip, .. }) in self.items().iter().enumerate() {
                if matches!(kind, Kind::Check(_)) {
                    let at_start = self.line_start(line as i32);
                    let mut at = at_start;
                    at.forward_chars(skip);
                    let mark = self.view.iter_location(&mark_of(&at_start)).x();
                    let gap = f64::from(self.view.iter_location(&at).x() - mark);
                    assert!((gap / scale - CHECK_INDENT).abs() <= 2.0, "{gap} at {scale}");
                }
            }
        }

        /// The toolbar comes and goes with the mouse and typing.
        pub fn check_toolbar(self: &Rc<Self>, wait: fn(u64)) {
            let delay = TOOLBAR_DELAY.as_millis() as u64 + 200;
            let shown = || {
                assert_ne!(self.toolbar.can_target(), self.page.has_css_class("toolbar-away"));
                self.toolbar.can_target()
            };
            self.show_toolbar();
            assert!(shown());
            wait(delay);
            assert!(!shown());
            // Elsewhere on the page, then near the toolbar.
            self.pointer_moved(9.0, TOOLBAR_REACH + 1.0);
            assert!(!shown());
            self.pointer_moved(9.0, TOOLBAR_REACH);
            assert!(shown());
            wait(delay);
            assert!(!shown());
            // Stays while the mouse is on it, until something is typed.
            self.pointer_moved(9.0, 10.0);
            wait(delay);
            assert!(shown());
            self.type_text("x");
            self.pointer_moved(9.0, 10.0);
            wait(delay);
            assert!(!shown());
            self.type_text("y");
            assert!(!shown());
        }

        pub fn go_to_line(&self, line: i32) {
            self.buffer.place_cursor(&self.line_end(line));
        }

        /// Checklists start where plain text does, other lists further in.
        pub fn check_indents(&self) {
            for (line, &Item { kind, .. }) in self.items().iter().enumerate() {
                let x = self.view.iter_location(&self.line_start(line as i32)).x();
                match kind {
                    Kind::Bullet | Kind::Number(_) => assert!(x > LIST_INDENT as i32),
                    _ => assert_eq!(x, LIST_INDENT as i32, "line {line}"),
                }
            }
        }

        /// Every level starts further in, and wrapped lines where the text does.
        pub fn check_nesting(&self) {
            let scale = f64::from(self.zoom()) / 100.0;
            let x = |at: &gtk::TextIter| f64::from(self.view.iter_location(at).x());
            let mut root = 0.0;
            for (line, item) in (0..).zip(self.items().iter().copied()) {
                let start = self.line_start(line);
                let mark = x(&mark_of(&start));
                if item.level == 0 {
                    root = mark;
                }
                let wanted = LEVEL_INDENT * f64::from(item.level);
                assert!(((mark - root) / scale - wanted).abs() <= 2.0, "line {line} at {scale}");
                let mut text = start;
                text.forward_chars(item.skip);
                let mut wrapped = start;
                if self.view.forward_display_line(&mut wrapped) && wrapped.line() == line {
                    let off = (x(&wrapped) - x(&text)) / scale;
                    // Bullets and numbers are not all as wide as their space.
                    let most = if matches!(item.kind, Kind::Check(_)) { 2.0 } else { 10.0 };
                    assert!(off.abs() <= most, "line {line} at {scale}: {off}");
                }
            }
        }

        /// The lines that show a checkbox. Panics if other text is tagged as one.
        pub fn boxes(&self) -> Vec<i32> {
            let mut lines = Vec::new();
            let mut at = self.buffer.start_iter();
            while !at.is_end() {
                if at.has_tag(&self.tags.check) {
                    assert!(at == mark_of(&self.line_start(at.line())));
                    assert!(matches!(at.char(), '☐' | '☑'));
                    lines.push(at.line());
                }
                at.forward_char();
            }
            lines
        }

        pub fn sees_cursor(&self) -> bool {
            self.cursor_visible()
        }

        pub fn select(&self, start: i32, end: i32) {
            let at = |o| self.buffer.iter_at_offset(o);
            self.buffer.select_range(&at(end), &at(start));
        }
    }

    /// Called from the single GTK test in main.rs: GTK is bound to one thread.
    pub fn run(store: Store) {
        let e = Editor::new(store, |m| panic!("{m}"));
        let reset = |text: &str| {
            e.path.replace(None);
            e.show(text);
            e.buffer.place_cursor(&e.buffer.end_iter());
        };

        for source in [
            "# T\n\n**b** *i* <u>u</u> ***<u>all</u>***\n- a\n- [ ] b\n- [x] c\n1. d\n2. e\n",
            "---\nx: y\n---\n5. a\n6. b\n   - nested\n7. c\n```\n1. x\n1. y\n- z\n```\n",
            "",
            "# T\n* a\n+ b\n**x *y*** `a*b` é😀\n",
        ] {
            reset(source);
            assert_eq!(e.markdown(), source);
        }

        // Inline styles, style toggled while typing.
        reset("");
        e.type_text("Hi\nab");
        e.toggle_format(Attr::Bold);
        e.type_text("cd");
        e.toggle_format(Attr::Bold);
        e.type_text("ef");
        assert_eq!(e.markdown(), "# Hi\n\nHi\nab**cd**ef\n");

        // Lists continue, end, and renumber.
        reset("");
        e.type_text("T\n- a\nb\n\nx\n1. one\ntwo\nthree\n\n[] do");
        assert_eq!(e.shown(), "T\n• a\n• b\nx\n1. one\n2. two\n3. three\n☐ do");
        assert_eq!(e.markdown(), "# T\n\nT\n- a\n- b\nx\n1. one\n2. two\n3. three\n- [ ] do\n");
        let two = e.line_start(5).offset();
        e.select(two, e.line_start(6).offset());
        e.buffer.delete_selection(true, true);
        assert!(e.shown().contains("1. one\n2. three\n"));
        // Deleting the first item restarts the list at 1.
        e.select(e.line_start(4).offset(), e.line_start(5).offset());
        e.buffer.delete_selection(true, true);
        assert!(e.shown().contains("x\n1. three\n"), "{}", e.shown());

        // Typing inside a prefix, splitting an item, deleting across items.
        reset("T\n- ab\n- cd\n");
        e.buffer.place_cursor(&e.line_start(1));
        e.type_text("x");
        assert_eq!(e.shown(), "T\n• xab\n• cd");
        e.type_text("\n");
        assert_eq!(e.shown(), "T\n• x\n• ab\n• cd");
        e.select(e.line_end(1).offset(), e.line_start(2).offset());
        e.buffer.delete_selection(true, true);
        assert_eq!(e.shown(), "T\n• xab\n• cd");
        e.buffer.place_cursor(&e.buffer.iter_at_line_offset(2, 2).unwrap());
        e.view.emit_backspace();
        assert_eq!(e.shown(), "T\n• xab\ncd");

        // Toolbar lists over a selection, and checking items off.
        reset("T\na\nb\n");
        e.select(2, 5);
        e.toggle_list(List::Number);
        assert_eq!(e.shown(), "T\n1. a\n2. b");
        e.toggle_list(List::Check);
        assert_eq!(e.shown(), "T\n☐ a\n☐ b");
        e.toggle_check(2);
        assert_eq!(e.markdown(), "T\n- [ ] a\n- [x] b\n");
        assert!(e.line_end(2).ends_tag(Some(&e.tags.done)));
        e.toggle_list(List::Check);
        assert_eq!(e.shown(), "T\na\nb");

        // Only the box character of real checklist lines becomes a checkbox.
        reset("T\n- [ ] a\n- [x] b\n```\n☐ code\n```\n");
        assert_eq!(e.boxes(), [1, 2]);
        e.toggle_check(1);
        assert_eq!(e.boxes(), [1, 2]);
        e.undo();
        assert_eq!(e.boxes(), [1, 2]);
        e.buffer.place_cursor(&e.line_start(1));
        e.type_text("x");
        assert_eq!((e.boxes(), e.line_text(1)), (vec![1, 2], "☐ xa".into()));
        e.type_text("\n");
        assert_eq!(e.boxes(), [1, 2, 3]);
        e.toggle_list(List::Check);
        assert_eq!(e.boxes(), [1, 3]);

        // Tab nests items below the one above, with marks by level.
        reset("");
        e.type_text("- a\nb");
        assert!(e.nest(true));
        assert_eq!((e.shown().as_str(), e.cursor_at()), ("• a\n\t◦ b", (1, 4)));
        assert!(e.nest(true));
        assert_eq!(e.shown(), "• a\n\t◦ b", "only one level at a time");
        e.type_text("\nc");
        e.nest(true);
        e.type_text("\nd");
        assert_eq!(e.shown(), "• a\n\t◦ b\n\t\t▪ c\n\t\t▪ d");
        // Enter on an empty item goes up one level at a time.
        e.type_text("\n\n");
        assert_eq!(e.line_text(4), "\t◦ ");
        e.type_text("\n");
        assert_eq!(e.line_text(4), "• ");
        e.type_text("\n");
        assert_eq!((e.line_text(4), e.buffer.line_count()), (String::new(), 5));
        assert!(!e.nest(true), "a tab in other text");
        e.type_text("x");
        assert!(e.markdown().ends_with("- a\n  - b\n    - c\n    - d\nx\n"));

        // Nested numbers are letters, and those around them go on counting.
        reset("1. a\n2. b\n3. c\n4. d\n");
        e.select(e.line_start(1).offset(), e.line_end(2).offset());
        e.nest(true);
        assert_eq!(e.shown(), "1. a\n\ta. b\n\tb. c\n2. d");
        assert_eq!(e.markdown(), "1. a\n   1. b\n   2. c\n2. d\n");
        e.nest(false);
        assert_eq!(e.shown(), "1. a\n2. b\n3. c\n4. d");
        e.undo();
        assert_eq!(e.shown(), "1. a\n\ta. b\n\tb. c\n2. d");
        e.undo();
        assert_eq!(e.shown(), "1. a\n2. b\n3. c\n4. d");
        e.redo();
        e.go_to_line(2);
        e.type_text("\ne");
        assert_eq!(e.shown(), "1. a\n\ta. b\n\tb. c\n\tc. e\n2. d");
        // Leaving a nested list continues the one around it.
        e.type_text("\n\n");
        assert_eq!(e.line_text(4), "2. ");

        // Checkboxes stay checkboxes, and work when nested.
        reset("- [ ] a\n- [x] b\n");
        e.nest(true);
        assert_eq!((e.shown().as_str(), e.boxes()), ("☐ a\n\t☑ b", vec![0, 1]));
        assert!(e.line_end(1).ends_tag(Some(&e.tags.done)));
        e.toggle_check(1);
        e.type_text("\nc");
        assert_eq!(e.markdown(), "- [ ] a\n  - [ ] b\n  - [ ] c\n");
        e.toggle_list(List::Bullet);
        assert_eq!(e.line_text(2), "\t◦ c");
        e.toggle_list(List::Number);
        assert_eq!(e.line_text(2), "\ta. c");

        // Nested items move along with theirs, whichever way it goes.
        let nested = "- a\n- b\n  - c\n    - d\n  - e\n- f\n";
        reset(nested);
        e.go_to_line(1);
        e.nest(true);
        assert_eq!(e.markdown(), "- a\n  - b\n    - c\n      - d\n    - e\n- f\n");
        e.nest(false);
        assert_eq!(e.markdown(), nested);
        e.nest(false);
        assert_eq!(e.markdown(), nested);
        e.go_to_line(0);
        e.nest(true);
        assert_eq!(e.markdown(), nested, "nothing to nest the first item in");
        e.select(e.line_start(1).offset(), e.line_start(2).offset());
        e.buffer.delete_selection(true, true);
        assert_eq!(e.markdown(), "- a\n  - c\n    - d\n  - e\n- f\n");
        e.select(e.line_start(0).offset(), e.line_start(1).offset());
        e.buffer.delete_selection(true, true);
        assert_eq!(e.markdown(), "- c\n  - d\n- e\n- f\n");

        // Backspace goes up a level, then ends the list.
        reset("- a\n  - b\n");
        for text in ["• b", "b"] {
            let skip = e.items()[1].skip;
            e.buffer.place_cursor(&e.buffer.iter_at_line_offset(1, skip).unwrap());
            e.view.emit_backspace();
            assert_eq!(e.line_text(1), text);
        }

        // Edits within a nested prefix.
        for offset in 0..3 {
            reset("- a\n  - b\n");
            e.buffer.place_cursor(&e.buffer.iter_at_line_offset(1, offset).unwrap());
            e.type_text("x");
            assert_eq!(e.shown(), "• a\n\t◦ xb", "at {offset}");
        }
        for (count, shown) in [(1, "• a\n• b. c"), (2, "• a\n\t b. c"), (3, "• a\nb. c")] {
            reset("- a\n  - b. c\n");
            let start = e.line_start(1).offset();
            let mut from = e.buffer.iter_at_offset(start);
            if count == 2 {
                from.forward_char();
            }
            let mut to = from;
            to.forward_chars(if count == 2 { 1 } else { count });
            e.select(from.offset(), to.offset());
            e.buffer.delete_selection(true, true);
            assert_eq!(e.shown(), shown);
        }
        e.select(e.line_end(0).offset(), e.line_end(0).offset());
        reset("- a\n  - b\n");
        e.select(e.line_end(0).offset(), e.line_start(1).offset());
        e.buffer.delete_selection(true, true);
        assert_eq!(e.shown(), "• ab");

        // Text that only looks nested stays as it is.
        let literal = "- a\n\ta. b\n\t◦ c\n    code\n";
        reset(literal);
        assert_eq!(e.items().iter().filter(|item| item.skip > 0).count(), 1);
        e.type_text("x");
        assert_eq!(e.markdown(), literal.replace("code", "codex"));

        // A mark typed behind a tab nests too.
        for (typed, shown) in [("\t- x", "\t◦ x"), ("\t1. x", "\ta. x"), ("\t[] x", "\t☐ x")] {
            reset("- a\ntext\n");
            e.select(e.line_start(1).offset(), e.line_end(1).offset());
            e.buffer.delete_selection(true, true);
            e.type_text(typed);
            assert_eq!(e.line_text(1), shown);
        }

        // Undo and redo keep formatting.
        reset("T\nword\n");
        e.select(2, 6);
        e.toggle_format(Attr::Italic);
        assert_eq!(e.markdown(), "T\n*word*\n");
        e.buffer.place_cursor(&e.buffer.end_iter());
        e.type_text("s");
        assert_eq!(e.markdown(), "T\n*words*\n");
        e.select(0, 7);
        e.buffer.delete_selection(true, true);
        e.undo();
        assert_eq!(e.markdown(), "T\n*words*\n".replace("words", "word"));
        e.undo();
        assert_eq!(e.markdown(), "T\nword\n");
        e.redo();
        assert_eq!(e.markdown(), "T\n*word*\n");
        for _ in 0..5 {
            e.undo();
        }
        assert_eq!(e.markdown(), "T\nword\n");
        e.cancel_timer();

        // Focus mode grays out all lines but those being worked on.
        let source = "T\n**a** b\n- [x] c\nd\n";
        reset(source);
        assert!(e.unfocused().is_empty());
        e.set_focus_mode(true);
        assert_eq!(e.unfocused(), [0, 1, 2]);
        e.go_to_line(1);
        assert_eq!(e.unfocused(), [0, 2, 3]);
        assert_eq!((e.markdown(), e.boxes()), (source.into(), vec![2]));
        e.type_text("\nnew");
        assert_eq!(e.unfocused(), [0, 1, 3, 4]);
        e.undo();
        e.select(e.line_start(1).offset(), e.line_end(2).offset());
        assert_eq!(e.unfocused(), [0, 3]);
        e.set_focus_mode(false);
        assert!(e.unfocused().is_empty());
        e.cancel_timer();

        // Undo steps share the lines that an edit did not touch.
        reset("T\n**a**\nb\nc\n");
        e.buffer.place_cursor(&e.line_end(2));
        e.type_text("x\ny");
        e.commit();
        {
            let history = e.history.borrow();
            let (old, new) = (&history[0].lines, &history.last().unwrap().lines);
            assert_eq!((old.len(), new.len()), (4, 5));
            for (i, j) in [(0, 0), (1, 1), (3, 4)] {
                assert!(Rc::ptr_eq(&old[i], &new[j]), "line {i}");
            }
        }
        e.undo();
        assert_eq!(e.markdown(), "T\n**a**\nb\nc\n");
        e.redo();
        assert_eq!(e.markdown(), "T\n**a**\nbx\ny\nc\n");
        e.cancel_timer();
    }
}
