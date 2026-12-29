mod editor;
mod list;
mod markdown;
mod settings;
mod store;
mod view;

use adw::prelude::*;
use editor::{Editor, SaveError};
use gtk::{gio, glib};
use list::NoteList;
use markdown::Attr;
use settings::{Session, Settings};
use std::cell::{OnceCell, RefCell};
use std::io;
use std::rc::{Rc, Weak};
use std::time::Duration;
use store::{Note, Store};

const APP_ID: &str = "xyz.kyta.Notebook";
/// How long to be out of focus before giving unused memory back.
const TRIM_DELAY: Duration = Duration::from_secs(2);

struct App {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    navigation: adw::NavigationView,
    editor: Rc<Editor>,
    list: Rc<NoteList>,
    settings: Settings,
    trim_timer: RefCell<Option<glib::SourceId>>,
}

/// Draws without the GPU: its drivers take far more memory than the whole app.
/// Must run before GTK and any other thread start.
fn use_software_renderer() {
    if std::env::var_os("GSK_RENDERER").is_none() {
        unsafe { std::env::set_var("GSK_RENDERER", "cairo") };
    }
}

/// Returns freed memory to the system, which glibc otherwise holds on to.
fn trim_memory() {
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }
}

fn main() -> glib::ExitCode {
    use_software_renderer();
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_startup(|app| {
        for (action, keys) in [
            ("win.new", &["<Ctrl>n"][..]),
            ("win.bold", &["<Ctrl>b"]),
            ("win.italic", &["<Ctrl>i"]),
            ("win.underline", &["<Ctrl>u"]),
            ("win.link", &["<Ctrl>k"]),
            ("win.check", &["<Ctrl>Return"]),
            ("win.undo", &["<Ctrl>z"]),
            ("win.redo", &["<Ctrl><Shift>z", "<Ctrl>y"]),
            ("win.focus-mode", &["<Ctrl><Shift>f"]),
            ("win.zoom-in", &["<Ctrl>plus", "<Ctrl>equal", "<Ctrl>KP_Add"]),
            ("win.zoom-out", &["<Ctrl>minus", "<Ctrl>KP_Subtract"]),
            ("win.zoom-reset", &["<Ctrl>0", "<Ctrl>KP_0"]),
            ("window.close", &["<Ctrl>w", "<Ctrl>q"]),
        ] {
            app.set_accels_for_action(action, keys);
        }
    });
    let main: OnceCell<Rc<App>> = OnceCell::new();
    app.connect_activate(move |app| {
        let store = Store::new(glib::user_data_dir().join("notebook"));
        let settings = Settings::new(glib::user_config_dir().join("notebook"));
        main.get_or_init(|| App::new(app, store, settings)).window.present();
    });
    app.run()
}

/// More room in the rows of the note list than Adwaita gives by default.
const LIST_CSS: &str = "
    .notes-list > row > box.header { margin-left: 15px; margin-right: 15px; }
    .notes-list > row > box.header > box.title {
        margin-top: 15px;
        margin-bottom: 15px;
        border-spacing: 6px;
    }
";

/// The choices of `list::color_scheme_button`: circles in the colors they stand
/// for. The selected one has a ring, and a checkmark in its lower right corner.
const COLOR_SCHEME_CSS: &str = "
    .color-schemes { margin: 6px; }
    .color-schemes > checkbutton {
        padding: 0;
        border-radius: 50%;
        box-shadow: inset 0 0 0 1px var(--border-color);
    }
    .color-schemes > checkbutton:checked { box-shadow: inset 0 0 0 2px var(--accent-bg-color); }
    .color-schemes > .light { background: white; }
    .color-schemes > .dark { background: #222226; }
    .color-schemes > .system { background: linear-gradient(135deg, white 49%, #222226 51%); }
    .color-schemes > checkbutton > radio {
        min-width: 16px;
        min-height: 16px;
        margin: 28px 0 0 28px;
        padding: 0;
        border: none;
        box-shadow: none;
        background: none;
        -gtk-icon-source: none;
    }
    .color-schemes > checkbutton > radio:checked {
        background: var(--accent-bg-color);
        color: var(--accent-fg-color);
        -gtk-icon-source: -gtk-icontheme('object-select-symbolic');
        -gtk-icon-size: 12px;
    }
";

/// Fades the toolbar below a note, and the line above it. Without animations, it goes at once.
const TOOLBAR_CSS: &str = "
    .note-toolbar { transition: opacity 250ms ease-out; }
    .note-scroller > undershoot.bottom { transition: box-shadow 250ms ease-out; }
    .toolbar-away .note-toolbar { opacity: 0; }
    .toolbar-away .note-scroller > undershoot.bottom { background: none; box-shadow: none; }
";

/// Styles the note list and the note text, a little softer than the default unless the user asked
/// for high contrast.
fn load_css(css: &gtk::CssProvider, style: &adw::StyleManager) {
    let color = match (style.is_high_contrast(), style.is_dark()) {
        (true, _) => "",
        (false, true) => "color: #c8c7c4;",
        (false, false) => "color: #505050;",
    };
    // Without a background, the window color shows through in any color scheme.
    css.load_from_string(&format!(
        "{LIST_CSS} {COLOR_SCHEME_CSS} {TOOLBAR_CSS}
        textview.note, textview.note > text {{ background: none; {color} }}"
    ));
}

/// Uses one of the `COLOR_SCHEMES`. Returns whether there is one of that name.
fn set_color_scheme(name: &str) -> bool {
    let known = settings::COLOR_SCHEMES.into_iter().find(|(known, _)| *known == name);
    if let Some((_, scheme)) = known {
        adw::StyleManager::default().set_color_scheme(scheme);
    }
    known.is_some()
}

/// Puts letters on whole pixels. By default, GTK places them in between on some
/// displays, where hinted letters can lose their top row of pixels. Other font
/// settings still come from the system.
fn align_text() {
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_font_rendering(gtk::FontRendering::Manual);
        settings.set_gtk_hint_font_metrics(true);
    }
}

/// Adds the icons that may be missing from the system's icon theme.
fn add_icons() {
    gio::resources_register_include!("notebook.gresource").expect("made by the build script");
    let display = gtk::gdk::Display::default().expect("GTK is running");
    gtk::IconTheme::for_display(&display).add_resource_path("/xyz/kyta/Notebook/icons");
}

impl App {
    fn new(app: &adw::Application, store: Store, settings: Settings) -> Rc<Self> {
        align_text();
        add_icons();
        let css = gtk::CssProvider::new();
        let style = adw::StyleManager::default();
        set_color_scheme(settings.color_scheme());
        load_css(&css, &style);
        let provider = css.clone();
        style.connect_dark_notify(move |style| load_css(&provider, style));
        let provider = css.clone();
        style.connect_high_contrast_notify(move |style| load_css(&provider, style));
        gtk::style_context_add_provider_for_display(
            &gtk::gdk::Display::default().expect("GTK is running"),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let session = settings.session();
        let this = Rc::new_cyclic(|this: &Weak<Self>| {
            let error = |this: &Weak<Self>| {
                let this = this.clone();
                move |message: &str| with(&this, |app| app.toast(message))
            };
            let (open, delete) = (this.clone(), this.clone());
            let editor = Editor::new(store.clone(), error(this));
            let list = NoteList::new(
                store,
                move |note| with(&open, |app| app.open(note)),
                move |note| with(&delete, |app| app.delete(note)),
                error(this),
            );
            let navigation = adw::NavigationView::new();
            navigation.add(&list.page);
            let toasts = adw::ToastOverlay::new();
            toasts.set_child(Some(&navigation));
            let window = adw::ApplicationWindow::builder()
                .application(app)
                .title("Notebook")
                .default_width(session.width)
                .default_height(session.height)
                .maximized(session.maximized)
                .width_request(460)
                .height_request(300)
                .content(&toasts)
                .build();
            let trim_timer = RefCell::default();
            Self { window, toasts, navigation, editor, list, settings, trim_timer }
        });

        let action = |name: &str, run: fn(&Rc<Self>)| {
            let action = gio::SimpleAction::new(name, None);
            let app = Rc::downgrade(&this);
            action.connect_activate(move |_, _| with(&app, run));
            this.window.add_action(&action);
        };
        action("new", Self::new_note);
        action("open-folder", Self::open_folder);
        action("bold", |app| app.edit(|e| e.toggle_format(Attr::Bold)));
        action("italic", |app| app.edit(|e| e.toggle_format(Attr::Italic)));
        action("underline", |app| app.edit(|e| e.toggle_format(Attr::Underline)));
        action("link", |app| app.edit(|e| e.edit_link()));
        action("check", |app| app.edit(|e| e.toggle_check_at_cursor()));
        action("undo", |app| app.edit(|e| e.undo()));
        action("redo", |app| app.edit(|e| e.redo()));
        action("zoom-in", |app| app.zoom(settings::zoom_in(app.editor.zoom())));
        action("zoom-out", |app| app.zoom(settings::zoom_out(app.editor.zoom())));
        action("zoom-reset", |app| app.zoom(Some(settings::DEFAULT_ZOOM)));
        let scheme = this.settings.color_scheme().to_variant();
        let action =
            gio::SimpleAction::new_stateful("color-scheme", Some(glib::VariantTy::STRING), &scheme);
        let app = Rc::downgrade(&this);
        action.connect_change_state(move |action, state| {
            let Some(name) = state.and_then(|state| state.str()) else { return };
            if !set_color_scheme(name) {
                return;
            }
            action.set_state(&name.to_variant());
            with(&app, |app| {
                if let Err(e) = app.settings.set_color_scheme(name) {
                    app.toast(&format!("Couldn’t save setting: {e}"));
                }
            });
        });
        this.window.add_action(&action);
        // Buttons that stay on or off, for all notes and the next start too.
        let toggle = |name: &str, on: bool, set: fn(&App, bool) -> io::Result<()>| {
            let action = gio::SimpleAction::new_stateful(name, None, &on.to_variant());
            let app = Rc::downgrade(&this);
            action.connect_change_state(move |action, state| {
                let Some(on) = state.and_then(|state| state.get::<bool>()) else { return };
                with(&app, |app| {
                    if !app.editing() {
                        return;
                    }
                    action.set_state(&on.to_variant());
                    if let Err(e) = set(app, on) {
                        app.toast(&format!("Couldn’t save setting: {e}"));
                    }
                });
            });
            this.window.add_action(&action);
        };
        toggle("focus-mode", this.settings.focus_mode(), |app, on| {
            app.editor.set_focus_mode(on);
            app.settings.set_focus_mode(on)
        });
        toggle("wide", this.settings.wide(), |app, on| {
            app.editor.set_wide(on);
            app.settings.set_wide(on)
        });
        this.editor.set_focus_mode(this.settings.focus_mode());
        this.editor.set_wide(this.settings.wide());
        let app = Rc::downgrade(&this);
        this.editor.connect_renaming(move || with(&app, |app| app.enable_editing()));
        let app = Rc::downgrade(&this);
        this.window.connect_visible_dialog_notify(move |_| with(&app, |app| app.enable_editing()));
        this.show_zoom(this.settings.zoom());

        let app = Rc::downgrade(&this);
        this.navigation.connect_popped(move |_, _| with(&app, Self::left_editor));
        let app = Rc::downgrade(&this);
        this.window.connect_close_request(move |_| {
            let Some(app) = app.upgrade() else { return glib::Propagation::Proceed };
            app.close()
        });
        let app = Rc::downgrade(&this);
        this.window.connect_is_active_notify(move |window| {
            with(&app, |app| {
                if window.is_active() {
                    app.focused();
                } else {
                    app.unfocused();
                }
            });
        });
        this.list.refresh();
        // Notes that are gone or can't be read just leave the list open.
        let note = session.note.and_then(|name| this.list.find(&name));
        if note.is_some_and(|path| this.editor.open(&path).is_ok()) {
            this.show_editor();
            this.editor.go_to_place((session.cursor, session.top));
        }
        this
    }

    /// Stores what to bring back at the next start.
    fn remember(&self) {
        // While maximized, this is still the size from before.
        let (width, height) = self.window.default_size();
        let note = self.editor.file_name().filter(|_| self.editing());
        let (cursor, top) = if note.is_some() { self.editor.place() } else { (0, 0) };
        let maximized = self.window.is_maximized();
        let session = Session { width, height, maximized, note, cursor, top };
        if let Err(e) = self.settings.set_session(&session) {
            self.toast(&format!("Couldn’t save window state: {e}"));
        }
    }

    fn focused(&self) {
        if let Some(timer) = self.trim_timer.take() {
            timer.remove();
        }
        // Pick up files changed by other programs in the meantime.
        if self.editing() {
            self.editor.check_disk();
        } else {
            self.list.refresh();
        }
    }

    fn unfocused(self: &Rc<Self>) {
        self.editor.save_pending();
        // Not only when closing, as logging out may not wait for that.
        if self.window.is_mapped() {
            self.remember();
        }
        let app = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(TRIM_DELAY, move || {
            with(&app, |app| {
                app.trim_timer.take();
                trim_memory();
            });
        });
        if let Some(old) = self.trim_timer.replace(Some(timer)) {
            old.remove();
        }
    }

    fn toast(&self, message: &str) {
        self.toasts.add_toast(adw::Toast::builder().title(message).use_markup(false).build());
    }

    fn editing(&self) -> bool {
        self.navigation.visible_page().is_some_and(|page| page == self.editor.page)
    }

    fn edit(&self, change: impl FnOnce(&Rc<Editor>)) {
        if self.editing() {
            change(&self.editor);
        }
    }

    /// Changes the zoom of all notes, now and for the next start.
    fn zoom(&self, percent: Option<i32>) {
        let Some(percent) = percent.filter(|_| self.editing()) else { return };
        self.show_zoom(percent);
        if let Err(e) = self.settings.set_zoom(percent) {
            self.toast(&format!("Couldn’t save zoom level: {e}"));
        }
    }

    fn show_zoom(&self, percent: i32) {
        self.editor.set_zoom(percent);
        self.enable("zoom-in", settings::zoom_in(percent).is_some());
        self.enable("zoom-out", settings::zoom_out(percent).is_some());
    }

    fn enable(&self, name: &str, enabled: bool) {
        let action = self.window.lookup_action(name).and_downcast::<gio::SimpleAction>();
        action.expect("added with the window").set_enabled(enabled);
    }

    /// The title and dialogs have their own undo, and no formatting.
    fn enable_editing(&self) {
        let elsewhere = self.editor.is_renaming() || self.window.visible_dialog().is_some();
        for name in ["undo", "redo", "bold", "italic", "underline", "link", "check"] {
            self.enable(name, !elsewhere);
        }
    }

    fn show_editor(&self) {
        if !self.editing() {
            self.navigation.push(&self.editor.page);
        }
        self.editor.view.grab_focus();
    }

    fn new_note(self: &Rc<Self>) {
        match self.editor.save() {
            Ok(()) => {}
            Err(SaveError::Conflict) => return self.ask_version(Self::new_note),
            Err(e) => return self.toast(&format!("Couldn’t save note: {e}")),
        }
        self.editor.open_new();
        self.show_editor();
    }

    /// Shows the notes in the file manager.
    fn open_folder(self: &Rc<Self>) {
        let folder = match self.list.folder() {
            Ok(folder) => gio::File::for_path(folder),
            Err(e) => return self.toast(&format!("Couldn’t open notes folder: {e}")),
        };
        let app = Rc::downgrade(self);
        gtk::FileLauncher::new(Some(&folder)).launch(
            Some(&self.window),
            gio::Cancellable::NONE,
            move |opened| {
                if let Err(e) = opened {
                    with(&app, |app| app.toast(&format!("Couldn’t open notes folder: {e}")));
                }
            },
        );
    }

    fn open(&self, note: &Note) {
        match self.editor.open(&note.path) {
            Ok(()) => self.show_editor(),
            Err(e) => self.toast(&format!("Couldn’t open note: {e}")),
        }
    }

    fn left_editor(self: &Rc<Self>) {
        match self.editor.save() {
            Ok(()) => self.editor.forget_history(),
            Err(e) => self.return_to_editor(e),
        }
        self.list.refresh();
    }

    /// Shows the note again rather than losing what was written.
    fn return_to_editor(self: &Rc<Self>, e: SaveError) {
        self.show_editor();
        match e {
            SaveError::Conflict => self.ask_version(|app| {
                app.navigation.pop();
            }),
            e => self.toast(&format!("Couldn’t save note: {e}")),
        }
    }

    /// Asks which version of the open note to keep, then goes on with what the
    /// question interrupted.
    fn ask_version(self: &Rc<Self>, then: fn(&Rc<Self>)) {
        if self.window.visible_dialog().is_some() {
            return;
        }
        let dialog = adw::AlertDialog::new(
            Some("Which Version to Keep?"),
            Some(
                "This note was changed outside Notebook while you were editing it. \
                 The version you don’t choose is moved to the trash.",
            ),
        );
        dialog.add_responses(&[
            ("cancel", "_Cancel"),
            ("disk", "Use _Disk Version"),
            ("mine", "_Keep Mine"),
        ]);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let app = Rc::downgrade(self);
        dialog.connect_response(None, move |_, response| {
            if response == "cancel" {
                return;
            }
            with(&app, |app| match app.editor.resolve(response == "mine") {
                Ok(()) => then(app),
                // The file changed or vanished again, which the editor shows.
                Err(SaveError::Conflict) => {}
                Err(e) => app.toast(&format!("Couldn’t save note: {e}")),
            });
        });
        dialog.present(Some(&self.window));
    }

    fn delete(self: &Rc<Self>, note: &Note) {
        let (path, modified) = (note.path.clone(), note.modified);
        let deleted = store::load(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| store::trash(&path).map(|()| text).map_err(|e| e.to_string()));
        match deleted {
            Ok(text) => {
                // The editor must not write this note back.
                self.editor.open_new();
                let toast = adw::Toast::builder().title("Moved to trash").button_label("Undo").build();
                let app = Rc::downgrade(self);
                toast.connect_button_clicked(move |_| {
                    with(&app, |app| {
                        if let Err(e) = store::restore(&path, &text, modified) {
                            app.toast(&format!("Couldn’t restore note: {e}"));
                        }
                        app.list.refresh();
                    });
                });
                self.toasts.add_toast(toast);
            }
            Err(e) => self.toast(&format!("Couldn’t delete note: {e}")),
        }
        self.list.refresh();
    }

    fn close(self: &Rc<Self>) -> glib::Propagation {
        let e = match self.editor.save() {
            Ok(()) => {
                self.remember();
                return glib::Propagation::Proceed;
            }
            Err(SaveError::Conflict) => {
                self.ask_version(|app| app.window.close());
                return glib::Propagation::Stop;
            }
            Err(e) => e,
        };
        let dialog = adw::AlertDialog::new(
            Some("Couldn’t Save Note"),
            Some(&format!("{e}\n\nClosing now loses your latest changes.")),
        );
        dialog.add_responses(&[("keep", "_Keep Open"), ("discard", "_Close Without Saving")]);
        dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("keep"));
        dialog.set_close_response("keep");
        let app = Rc::downgrade(self);
        dialog.connect_response(Some("discard"), move |_, _| {
            with(&app, |app| {
                app.editor.open_new();
                app.window.close();
            });
        });
        dialog.present(Some(&self.window));
        glib::Propagation::Stop
    }
}

/// Runs `f` if this still exists. Handlers hold weak references, as strong ones
/// would keep what they belong to alive forever.
fn with<T>(this: &Weak<T>, f: impl FnOnce(&Rc<T>)) {
    if let Some(this) = this.upgrade() {
        f(&this);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::time::Instant;

    fn wait(ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Renders the window to a PNG if NOTES_SCREENSHOTS names a directory.
    fn screenshot(app: &App, name: &str) {
        let Some(dir) = std::env::var_os("NOTES_SCREENSHOTS") else { return };
        wait(700);
        let (width, height) = (app.window.width() as f64, app.window.height() as f64);
        let snapshot = gtk::Snapshot::new();
        gtk::WidgetPaintable::new(Some(&app.window)).snapshot(&snapshot, width, height);
        let texture = app.window.renderer().unwrap().render_texture(snapshot.to_node().unwrap(), None);
        texture.save_to_png(Path::new(&dir).join(name)).unwrap();
    }

    /// Where the baselines of all monospace text on screen are.
    fn baselines(node: &gtk::gsk::RenderNode, y: f32, found: &mut Vec<f32>) {
        use gtk::gsk::*;
        if let Some(text) = node.downcast_ref::<TextNode>() {
            if text.font().describe().to_string().contains("Mono") {
                found.push(y + text.offset().y());
            }
        } else if let Some(all) = node.downcast_ref::<ContainerNode>() {
            (0..all.n_children()).for_each(|i| baselines(&all.child(i), y, found));
        } else if let Some(moved) = node.downcast_ref::<TransformNode>() {
            baselines(&moved.child(), y + moved.transform().to_translate().1, found);
        } else if let Some(clip) = node.downcast_ref::<ClipNode>() {
            baselines(&clip.child(), y, found);
        } else if let Some(clip) = node.downcast_ref::<RoundedClipNode>() {
            baselines(&clip.child(), y, found);
        } else if let Some(faint) = node.downcast_ref::<OpacityNode>() {
            baselines(&faint.child(), y, found);
        }
    }

    /// Where the tops of all empty checkboxes in the view are.
    fn boxes(view: &view::NoteView) -> Vec<f32> {
        use adw::subclass::prelude::ObjectSubclassIsExt;
        use gtk::gsk::*;
        fn find(node: &RenderNode, y: f32, found: &mut Vec<f32>) {
            if let Some(border) = node.downcast_ref::<BorderNode>() {
                found.push(y + border.outline().bounds().y());
            } else if let Some(all) = node.downcast_ref::<ContainerNode>() {
                (0..all.n_children()).for_each(|i| find(&all.child(i), y, found));
            } else if let Some(moved) = node.downcast_ref::<TransformNode>() {
                find(&moved.child(), y + moved.transform().to_translate().1, found);
            } else if let Some(clip) = node.downcast_ref::<ClipNode>() {
                find(&clip.child(), y, found);
            }
        }
        // Not with a paintable, which stays empty while a new layout is due.
        let snapshot = gtk::Snapshot::new();
        adw::subclass::prelude::WidgetImpl::snapshot(view.imp(), &snapshot);
        let mut found = Vec::new();
        find(&snapshot.to_node().unwrap(), 0.0, &mut found);
        found
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut files: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        files.sort();
        files.iter().map(|f| fs::read_to_string(f).unwrap()).collect()
    }

    /// Whether a label with this text is in the window, such as in a message.
    fn says(widget: &impl IsA<gtk::Widget>, text: &str) -> bool {
        let widget = widget.upcast_ref::<gtk::Widget>();
        widget.downcast_ref::<gtk::Label>().is_some_and(|label| label.text() == text)
            || std::iter::successors(widget.first_child(), |child| child.next_sibling())
                .any(|child| says(&child, text))
    }

    /// Closes all messages, including those still waiting for their turn.
    fn dismiss(app: &App) {
        fn close(widget: &gtk::Widget) -> bool {
            if let Some(button) = widget.downcast_ref::<gtk::Button>()
                && button.icon_name().is_some_and(|name| name == "window-close-symbolic")
            {
                button.emit_clicked();
                return true;
            }
            std::iter::successors(widget.first_child(), |child| child.next_sibling())
                .any(|child| close(&child))
        }
        let messages = || {
            std::iter::successors(app.toasts.first_child(), |child| child.next_sibling())
                .filter(|child| child != app.navigation.upcast_ref::<gtk::Widget>())
                .collect::<Vec<_>>()
        };
        for _ in 0..50 {
            if !messages().iter().any(close) {
                return;
            }
            wait(300);
        }
        panic!("messages keep coming");
    }

    /// How nested lists look.
    fn check_nested(app: &Rc<App>, dir: &Path) {
        let e = &app.editor;
        let path = dir.join("nested.md");
        let long = "a long item that needs more than one line, so that it is wrapped";
        let text = format!(
            "# Nested\n\n- one\n  - two\n    - three, {long}\n      - four\n\n\
             1. one\n   1. two, {long}\n   2. two\n      1. three\n2. one\n\n\
             - [ ] one\n  - [x] two\n    - [ ] three, {long}\n  - two\n- [x] one\n\n\
             - one\n  - [ ] two\n"
        );
        fs::write(&path, &text).unwrap();
        e.open(&path).unwrap();
        app.show_editor();
        e.view.grab_focus();
        for zoom in [100, 50, 80, 110, 200, 300] {
            app.editor.set_zoom(zoom);
            wait(400);
            e.check_nesting();
            e.check_cursors();
            e.check_gaps();
            if zoom <= 100 {
                e.check_clicking();
            }
            if zoom == 100 || zoom == 300 {
                screenshot(app, &format!("nested-{zoom}.png"));
            }
        }
        e.set_zoom(100);
        assert_eq!(e.markdown(), text);
        e.save().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        // The deepest level still fits.
        let deep: String = (0..9).map(|i| format!("{}- {long}\n", "  ".repeat(i))).collect();
        fs::write(&path, deep).unwrap();
        e.open(&path).unwrap();
        app.window.set_default_size(420, 500);
        screenshot(app, "nested-deep.png");
        app.window.set_default_size(720, 680);
        e.open_new();
        fs::remove_file(&path).unwrap();
        wait(300);
    }

    /// Choosing between light and dark on the main page.
    fn check_color_schemes(app: &Rc<App>) {
        fn find<T: IsA<gtk::Widget>>(widget: &gtk::Widget, found: &mut Vec<T>) {
            found.extend(widget.downcast_ref::<T>().cloned());
            std::iter::successors(widget.first_child(), |child| child.next_sibling())
                .for_each(|child| find(&child, found));
        }
        let manager = adw::StyleManager::default();
        let before = manager.color_scheme();
        let mut buttons: Vec<gtk::MenuButton> = Vec::new();
        find(app.list.page.upcast_ref(), &mut buttons);
        let mut choices: Vec<gtk::CheckButton> = Vec::new();
        find(buttons[0].popover().unwrap().upcast_ref(), &mut choices);
        assert_eq!(choices.len(), 3);
        assert!(!app.editing());
        for (i, dark) in [(2, Some(true)), (1, Some(false)), (0, None)] {
            choices[i].emit_activate();
            wait(100);
            let (name, scheme) = settings::COLOR_SCHEMES[i];
            assert_eq!((app.settings.color_scheme(), manager.color_scheme()), (name, scheme));
            assert!(dark.is_none_or(|dark| manager.is_dark() == dark));
            let selected: Vec<bool> = choices.iter().map(|choice| choice.is_active()).collect();
            assert_eq!(selected, [i == 0, i == 1, i == 2]);
        }
        let pink = "pink".to_variant();
        gio::prelude::ActionGroupExt::activate_action(&app.window, "color-scheme", Some(&pink));
        assert_eq!(app.settings.color_scheme(), "system");
        manager.set_color_scheme(before);
    }

    /// Making, changing and using links.
    fn check_links(app: &Rc<App>, dir: &Path) {
        let e = &app.editor;
        let path = dir.join("links.md");
        let open = |text: &str| {
            fs::write(&path, text).unwrap();
            e.open(&path).unwrap();
            app.show_editor();
            wait(400);
        };
        let dialog = |heading: &str, text: &str, address: &str| {
            wait(300);
            let expected = (heading.to_string(), text.to_string(), address.to_string());
            assert_eq!(e.link_dialog(), Some(expected));
        };
        let link = |start: i32, end: i32, address: &str| {
            vec![(start, Some(address.to_string())), (end, None)]
        };
        let enabled = |name: &str| app.window.lookup_action(name).unwrap().is_enabled();

        // Files are shown and kept as they are.
        let text = "# T\n\nsee [the *site*](https://a.b/c_(d)) now\n![i](j) [t](u \"v\")\n";
        open(text);
        assert_eq!(e.shown(), "see the site now\n![i](j) [t](u \"v\")");
        assert_eq!(e.links(), link(4, 12, "https://a.b/c_(d)"));
        assert_eq!(e.markdown(), text);

        // Selected text gets linked, and stays the same otherwise.
        open("# T\n\nsome **bold** words\n");
        e.select(5, 9);
        WidgetExt::activate_action(&app.window, "win.link", None).unwrap();
        dialog("Insert Link", "bold", "");
        assert!(!enabled("undo") && !enabled("bold"));
        screenshot(app, "link-dialog.png");
        e.answer_link(None, "example.com", "apply");
        wait(400);
        assert!(enabled("undo") && enabled("bold"));
        assert_eq!(e.markdown(), "# T\n\nsome **[bold](https://example.com)** words\n");
        // Typing at its end does not extend it, but typing inside does.
        e.type_text("er");
        e.select(7, 7);
        e.type_text("xx");
        assert_eq!(e.shown(), "some boxxlder words");
        assert_eq!(e.links(), link(5, 11, "https://example.com"));
        e.undo();
        e.undo();
        e.undo();
        assert_eq!(e.markdown(), "# T\n\nsome **bold** words\n");
        e.redo();
        assert_eq!(e.links(), link(5, 9, "https://example.com"));

        // The context menu, on links and elsewhere.
        assert_eq!(e.menu(1, None), ["Insert _Link…"]);
        let all = ["_Open Link", "Copy _Link", "_Edit Link…", "_Remove Link"];
        // Messages wait for earlier ones.
        dismiss(app);
        assert_eq!(e.menu(6, Some("link.copy")), all);
        let copied = Rc::new(RefCell::new(None));
        let found = copied.clone();
        e.view.clipboard().read_text_async(gio::Cancellable::NONE, move |text| {
            found.replace(text.unwrap());
        });
        wait(300);
        assert_eq!(copied.borrow().as_deref(), Some("https://example.com"));
        assert!(says(&app.toasts, "Link copied"));
        dismiss(app);
        e.select(0, 0);
        e.menu(6, Some("link.edit"));
        dialog("Edit Link", "bold", "https://example.com");
        e.answer_link(Some("strong"), "a@b.c", "apply");
        wait(300);
        assert_eq!(e.markdown(), "# T\n\nsome **[strong](mailto:a@b.c)** words\n");
        e.menu(6, Some("link.remove"));
        assert_eq!(e.markdown(), "# T\n\nsome **strong** words\n");

        // Without a selection there is new text, or else the address.
        open("- one\n- two\n");
        e.select(6, 6);
        e.edit_link();
        dialog("Insert Link", "", "");
        e.answer_link(None, "x.y", "apply");
        wait(300);
        assert_eq!(e.markdown(), "- one\n- [x.y](https://x.y)two\n");
        // At the cursor, a link is edited as a whole, or removed.
        e.edit_link();
        dialog("Edit Link", "x.y", "https://x.y");
        e.answer_link(None, "https://x.y", "cancel");
        wait(300);
        e.edit_link();
        wait(300);
        e.answer_link(None, "https://x.y", "remove");
        wait(300);
        assert_eq!(e.markdown(), "- one\n- x.ytwo\n");

        // Across lines, without the marks and line breaks.
        e.select(0, 12);
        e.edit_link();
        e.answer_link(None, "/z", "apply");
        wait(300);
        assert_eq!(e.markdown(), "- [one](/z)\n- [x.yt](/z)wo\n");
        // Breaking and joining lines keeps links whole.
        e.select(3, 3);
        e.type_text("\n");
        assert_eq!(e.markdown(), "- [o](/z)\n- [ne](/z)\n- [x.yt](/z)wo\n");
        e.view.emit_backspace();
        e.view.emit_backspace();
        assert_eq!(e.markdown(), "- [one](/z)\n- [x.yt](/z)wo\n");

        // Written out by hand, with undo to get the literal text back.
        open("a\n");
        e.select(1, 1);
        e.type_text(" [b c](d.e)");
        assert_eq!((e.shown().as_str(), e.markdown().as_str()), ("a b c", "a [b c](d.e)\n"));
        e.type_text("!");
        assert_eq!(e.markdown(), "a [b c](d.e)!\n");
        e.undo();
        assert_eq!(e.shown(), "a [b c](d.e)");
        assert_eq!(e.markdown(), "a \\[b c\\](d.e)\n");

        // New text from outside closes the question about the old one.
        open("old\n");
        e.select(0, 3);
        e.edit_link();
        wait(300);
        fs::write(&path, "new\n").unwrap();
        wait(900);
        assert!(e.link_dialog().is_none() && app.window.visible_dialog().is_none());
        assert_eq!(e.shown(), "new");

        // Lines are at the same distance from the text everywhere.
        open("# T\n\na [long link that takes more than one row in a window as wide as this one is](x.y) b\n<u>under</u> 😀 [x](y.z)\n- [x] <u>do</u> [it](x.y)\n");
        for zoom in [100, 50, 80, 110, 200, 300] {
            e.set_zoom(zoom);
            wait(400);
            let (width, height) = (e.view.width() as f64, e.view.height() as f64);
            let snapshot = gtk::Snapshot::new();
            gtk::WidgetPaintable::new(Some(&e.view)).snapshot(&snapshot, width, height);
            let mut letters = Vec::new();
            baselines(&snapshot.to_node().unwrap(), 0.0, &mut letters);
            let lines = e.view.underlines();
            // The long one fits on one row when small.
            assert!(lines.len() >= if zoom < 100 { 5 } else { 6 }, "{lines:?}");
            for (area, _) in lines {
                let (_, y) = e.view.buffer_to_window_coords(gtk::TextWindowType::Widget, 0, area.y() as i32);
                let gap = 3.0 * zoom as f32 / 100.0;
                let near = letters.iter().any(|letter| (y as f32 - letter - gap).abs() <= 1.0);
                assert!(near, "{y} for {letters:?} at {zoom}");
            }
            if zoom == 100 || zoom == 200 {
                screenshot(app, &format!("underlines-{zoom}.png"));
            }
        }
        e.set_zoom(100);

        // Checkboxes move along with their text, even in a frame that is drawn
        // before GTK has measured a new line above them.
        open("text\n- [ ] a\n- [ ] b\n- [ ] c\n");
        wait(400);
        let before = boxes(&e.view);
        assert_eq!(before.len(), 3);
        e.go_to_line(0);
        e.type_text("\n");
        let first = boxes(&e.view);
        wait(400);
        let settled = boxes(&e.view);
        assert!(settled[0] > before[0], "{settled:?} after {before:?}");
        assert_eq!(first, settled, "before: {before:?}");

        // Pure white on dark, and the opposite on light.
        open("# Links\n\nplain text, [a link](https://a.b) and *italic*\n- [ ] do [this](c.d)\n- [x] did [that](c.d)\n- see [**bold** link](e.f)\n");
        let manager = adw::StyleManager::default();
        assert_eq!(e.link_color(), gtk::gdk::RGBA::WHITE);
        screenshot(app, "links-dark.png");
        manager.set_color_scheme(adw::ColorScheme::ForceLight);
        assert_eq!(e.link_color(), gtk::gdk::RGBA::BLACK);
        screenshot(app, "links-light.png");
        manager.set_color_scheme(adw::ColorScheme::ForceDark);
        e.set_focus_mode(true);
        screenshot(app, "links-focus.png");
        e.set_focus_mode(false);
        app.window.set_default_size(460, 500);
        screenshot(app, "links-narrow.png");
        app.window.set_default_size(720, 680);
        dismiss(app);
        e.open_new();
        fs::remove_file(&path).unwrap();
        wait(300);
    }

    /// Other programs changing the open note.
    fn check_sync(app: &Rc<App>, dir: &Path, trash: &Path) {
        const UPDATED: &str = "Note updated from disk";
        const DELETED: &str = "This note was deleted outside Notebook";
        let e = &app.editor;
        let path = dir.join("synced.md");
        let read = || fs::read_to_string(&path).unwrap();
        // The way Syncthing does it, and most others.
        let replace = |text: &str| {
            fs::write(dir.join(".syncthing.synced.md.tmp"), text).unwrap();
            fs::rename(dir.join(".syncthing.synced.md.tmp"), &path).unwrap();
        };
        let open = |text: &str| {
            dismiss(app);
            fs::write(&path, text).unwrap();
            e.open(&path).unwrap();
            app.show_editor();
            wait(400);
            assert!(!e.in_conflict() && !says(&app.toasts, UPDATED));
        };
        let trashed = || if trash.exists() { files(trash) } else { Vec::new() };
        let answer = |response: &str| {
            let dialog = app.window.visible_dialog().expect("a question");
            let dialog = dialog.downcast::<adw::AlertDialog>().unwrap();
            dialog.emit_by_name::<()>("response", &[&response]);
            dialog.force_close();
            wait(400);
        };
        let start = trashed().len();

        // Without changes here, the new version is loaded, and can be undone.
        open("# T\n\none\ntwo\n[link](x)\n");
        e.go_to_line(2);
        let column = e.cursor_at().1;
        replace("# New\n\nzero\none\ntwo\n[link](x)\n");
        wait(600);
        assert_eq!((e.title().as_str(), e.shown().as_str()), ("New", "zero\none\ntwo\nlink"));
        assert_eq!(e.cursor_at(), (3, column));
        assert!(says(&app.toasts, UPDATED) && !e.in_conflict());
        fs::write(&path, "# New\n\nin place\n").unwrap();
        wait(1200);
        assert_eq!(e.shown(), "in place");
        e.undo();
        e.undo();
        assert_eq!(e.shown(), "one\ntwo\nlink");
        e.save().unwrap();
        assert_eq!(read(), "# New\n\none\ntwo\n[link](x)\n");
        e.redo();
        assert_eq!(e.shown(), "zero\none\ntwo\nlink");
        e.save().unwrap();

        // Saving is not mistaken for another program.
        open("a\n");
        for _ in 0..3 {
            e.type_text("b");
            wait(900);
        }
        assert!(read().contains("bbb") && !e.in_conflict() && !says(&app.toasts, UPDATED));
        assert_eq!(trashed().len(), start);

        // With changes here, nothing is written until one version is chosen.
        for keep_mine in [true, false] {
            let count = trashed().len();
            open("# T\n\nbase\n");
            e.type_text("mine ");
            replace("# T\n\ntheirs\n");
            wait(400);
            assert!(e.in_conflict());
            e.type_text("too ");
            wait(700);
            assert_eq!(read(), "# T\n\ntheirs\n");
            // The choice is about the newest version.
            replace("# T\n\nnewest\n");
            wait(700);
            assert!(e.in_conflict());
            if keep_mine {
                screenshot(app, "conflict-dark.png");
                let manager = adw::StyleManager::default();
                manager.set_color_scheme(adw::ColorScheme::ForceLight);
                app.window.set_default_size(420, 500);
                screenshot(app, "conflict-narrow.png");
                manager.set_color_scheme(adw::ColorScheme::ForceDark);
                app.window.set_default_size(720, 680);
            }
            assert_eq!(e.shown(), "mine too base");
            e.choose(keep_mine);
            wait(700);
            assert!(!e.in_conflict());
            let (mine, newest) = ("# T\n\nmine too base\n", "# T\n\nnewest\n");
            let (kept, other) = if keep_mine { (mine, newest) } else { (newest, mine) };
            assert_eq!((read().as_str(), e.markdown().as_str()), (kept, kept));
            assert_eq!(trashed().len(), count + 1);
            assert!(trashed().iter().any(|text| text == other));
            assert!(!dir.join("synced-other.md").exists());
            e.type_text("x");
            e.save().unwrap();
        }

        // Conflicts end by themselves when both sides agree again.
        open("base\n");
        let count = trashed().len();
        e.type_text("x");
        replace("theirs\n");
        wait(400);
        assert!(e.in_conflict());
        replace("xbase\n");
        wait(500);
        assert!(!e.in_conflict());
        e.type_text("y");
        replace("theirs\n");
        wait(400);
        assert!(e.in_conflict());
        e.undo();
        wait(900);
        assert!(!e.in_conflict());
        assert_eq!((e.shown().as_str(), read().as_str()), ("theirs", "theirs\n"));

        // Titles count as changes too.
        open("# T\n\nbase\n");
        e.enter_title("Mine");
        replace("# Theirs\n\nbase\n");
        wait(500);
        assert!(!e.in_conflict());
        e.confirm_title();
        assert!(e.in_conflict());
        assert_eq!(read(), "# Theirs\n\nbase\n");
        e.choose(false);
        assert_eq!(e.title(), "Theirs");
        assert_eq!(trashed().len(), count + 1);
        e.enter_title("Theirs");
        replace("# Again\n\nbase\n");
        wait(500);
        e.cancel_title();
        assert_eq!(e.title(), "Again");

        // Without the watch, saving still notices, and so does coming back.
        open("base\n");
        e.stop_watching();
        e.type_text("x");
        replace("theirs\n");
        assert!(matches!(e.save(), Err(SaveError::Conflict)));
        assert_eq!(read(), "theirs\n");
        e.choose(false);
        replace("later\n");
        app.focused();
        assert_eq!(e.shown(), "later");

        // If the trash fails, nothing is lost and the question stays.
        let away = trash.parent().unwrap().with_extension("away");
        fs::rename(trash.parent().unwrap(), &away).unwrap();
        fs::write(trash.parent().unwrap(), "in the way").unwrap();
        e.type_text("x");
        replace("theirs\n");
        for keep_mine in [true, false] {
            assert!(matches!(e.save(), Err(SaveError::Conflict)));
            e.choose(keep_mine);
            assert!(e.in_conflict());
            assert_eq!((read().as_str(), e.shown().as_str()), ("theirs\n", "lxater"));
            assert!(!dir.join("synced-other.md").exists());
        }
        fs::remove_file(trash.parent().unwrap()).unwrap();
        fs::rename(&away, trash.parent().unwrap()).unwrap();

        // Leaving in any way asks first.
        let leave: [(&str, fn(&Rc<App>)); 3] = [
            ("back", |app| {
                app.navigation.pop();
            }),
            ("new", App::new_note),
            ("close", |app| assert_eq!(app.close(), glib::Propagation::Stop)),
        ];
        for (name, leave) in leave {
            for response in ["cancel", "mine", "disk"] {
                // Closing for real would end the test.
                if (name, response) == ("close", "mine") || (name, response) == ("close", "disk") {
                    continue;
                }
                open("base\n");
                e.type_text("mine ");
                replace("theirs\n");
                leave(app);
                wait(400);
                assert!(app.editing());
                if name == "back" && response == "cancel" {
                    screenshot(app, "conflict-dialog.png");
                }
                answer(response);
                assert_eq!(read(), if response == "mine" { "mine base\n" } else { "theirs\n" });
                if response == "cancel" {
                    assert!(app.editing() && e.in_conflict());
                    assert_eq!(e.shown(), "mine base");
                    e.choose(true);
                    assert_eq!(read(), "mine base\n");
                } else if name == "back" {
                    assert!(!app.editing());
                } else {
                    assert_eq!((app.editing(), e.shown().as_str()), (true, ""));
                }
            }
        }

        // A deleted note stays open, and comes back once it is edited.
        open("base\n");
        fs::remove_file(&path).unwrap();
        wait(600);
        assert!(says(&app.toasts, DELETED) && !e.in_conflict());
        assert_eq!(e.shown(), "base");
        e.save().unwrap();
        assert!(!path.exists());
        e.type_text("x");
        e.save().unwrap();
        assert_eq!(read(), "xbase\n");
        app.navigation.pop();
        wait(400);

        // Notes in the list are not reloaded.
        dismiss(app);
        replace("elsewhere\n");
        wait(600);
        assert!(!says(&app.toasts, UPDATED));
        fs::remove_file(&path).unwrap();
    }

    /// One test drives the whole UI, because GTK only works on one thread.
    #[test]
    fn interface() {
        use_software_renderer();
        // Keep test notes out of the real trash. Nothing else runs in parallel
        // that reads this variable.
        let data = glib::user_cache_dir().join(format!("notes-test-data-{}", std::process::id()));
        unsafe { std::env::set_var("XDG_DATA_HOME", &data) };
        if adw::init().is_err() {
            eprintln!("no display, skipping the interface test");
            return;
        }
        // On the same file system as the test's data folder, for the trash.
        let dir = glib::user_cache_dir().join(format!("notes-test-{}", std::process::id()));
        let store = Store::new(dir.clone());
        editor::tests::run(store.clone());

        let gtk_app = adw::Application::builder()
            .application_id("xyz.kyta.NotebookTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        gtk_app.register(gio::Cancellable::NONE).unwrap();
        let app = App::new(&gtk_app, store, Settings::new(data.join("config")));
        app.window.present();
        screenshot(&app, "empty.png");

        // An empty new note leaves nothing behind.
        app.new_note();
        wait(50);
        app.navigation.pop();
        wait(400);
        assert!(!dir.exists());

        // Autosave without leaving the editor.
        app.new_note();
        app.editor.type_text("Groceries\n[] milk\neggs");
        assert!(!dir.exists());
        wait(700);
        assert_eq!(files(&dir), ["# Groceries\n\nGroceries\n- [ ] milk\n- [ ] eggs\n"]);

        // Losing focus saves at once, and coming back stops the cleanup.
        app.editor.type_text("!");
        app.unfocused();
        assert_eq!(files(&dir), ["# Groceries\n\nGroceries\n- [ ] milk\n- [ ] eggs!\n"]);
        assert!(app.trim_timer.borrow().is_some());
        app.focused();
        assert!(app.trim_timer.borrow().is_none());
        app.navigation.pop();
        wait(400);

        // Closing right after typing saves at once.
        app.new_note();
        app.editor.type_text("Trip <plan> & *more*\nSome ");
        app.editor.toggle_format(Attr::Bold);
        app.editor.type_text("bold");
        app.editor.toggle_format(Attr::Bold);
        app.editor.type_text(", ");
        app.editor.toggle_format(Attr::Italic);
        app.editor.type_text("italic");
        app.editor.toggle_format(Attr::Italic);
        app.editor.type_text(" and ");
        app.editor.toggle_format(Attr::Underline);
        app.editor.type_text("underlined");
        app.editor.toggle_format(Attr::Underline);
        app.editor.type_text(" text.\n- a bullet\nanother\n\n1. first\nsecond\n\n[] todo\n");
        app.editor.type_text("finished");
        app.editor.toggle_check_at_cursor();
        assert_eq!(app.close(), glib::Propagation::Proceed);
        let second = files(&dir).into_iter().find(|f| f.contains("Trip")).unwrap();
        assert_eq!(
            second,
            "# Trip <plan> & \\*more\\*\n\nTrip <plan> & \\*more\\*\nSome **bold**, *italic* and <u>underlined</u> text.\n\
             - a bullet\n- another\n1. first\n2. second\n- [ ] todo\n- [x] finished\n"
        );

        wait(100);
        app.editor.check_clicking();
        app.editor.check_indents();
        app.editor.check_gaps();

        let manager = adw::StyleManager::default();
        // Changes a real setting, so only on request and with a throwaway config.
        if std::env::var_os("NOTES_TEST_LIVE_THEME").is_some() {
            for (scheme, dark) in [("prefer-dark", true), ("default", false), ("prefer-dark", true)] {
                std::process::Command::new("gsettings")
                    .args(["set", "org.gnome.desktop.interface", "color-scheme", scheme])
                    .status()
                    .unwrap();
                wait(500);
                assert_eq!(manager.is_dark(), dark, "after switching to {scheme}");
            }
            println!("live theme switch works");
        }
        manager.set_color_scheme(adw::ColorScheme::ForceLight);
        screenshot(&app, "editor-light.png");
        let light = app.editor.view.color();
        manager.set_color_scheme(adw::ColorScheme::ForceDark);
        screenshot(&app, "editor-dark.png");
        let dark = app.editor.view.color();
        if !manager.is_high_contrast() {
            assert_eq!(light, gtk::gdk::RGBA::parse("#505050").unwrap());
            assert_eq!(dark, gtk::gdk::RGBA::parse("#c8c7c4").unwrap());
        }
        manager.set_color_scheme(adw::ColorScheme::ForceLight);

        // Changed text is repainted whole, but a blinking cursor is left alone.
        app.editor.go_to_line(7);
        wait(300);
        let painted = app.editor.view.repaints();
        wait(1500);
        assert_eq!(app.editor.view.repaints(), painted);
        app.editor.go_to_line(1);
        app.editor.toggle_format(Attr::Bold);
        app.editor.toggle_format(Attr::Bold);
        wait(100);
        assert_eq!(app.editor.view.repaints(), painted);
        app.editor.check(6);
        wait(500);
        app.editor.check(6);
        wait(500);
        assert!(app.editor.view.repaints() > painted + 2);
        app.editor.go_to_line(7);

        // Focus mode, on a finished item between other lines.
        let toggle_focus = || {
            gio::prelude::ActionGroupExt::activate_action(&app.window, "focus-mode", None);
        };
        app.window.settings().set_gtk_enable_animations(true);
        toggle_focus();
        wait(500);
        assert_eq!(app.editor.unfocused(), [0, 1, 2, 3, 4, 5, 6]);
        screenshot(&app, "focus-light.png");
        manager.set_color_scheme(adw::ColorScheme::ForceDark);
        app.editor.go_to_line(1);
        screenshot(&app, "focus-dark.png");
        manager.set_color_scheme(adw::ColorScheme::ForceLight);
        wait(500);
        // Moving fades from line to line, even when interrupted.
        app.editor.go_to_line(7);
        let start = Instant::now();
        while !app.editor.fading() {
            assert!(start.elapsed() < Duration::from_secs(5), "no fade");
            wait(5);
        }
        app.editor.go_to_line(3);
        wait(500);
        assert!(!app.editor.fading());
        assert_eq!(app.editor.unfocused(), [0, 1, 2, 4, 5, 6, 7]);
        // Checking an unfocused item fades its line, but keeps it gray.
        app.editor.check(6);
        assert_eq!(app.editor.check_shades(), [1]);
        assert_eq!(app.editor.unfocused(), [0, 1, 2, 4, 5, 6, 7]);
        assert!(!app.editor.fading());
        wait(500);
        assert!(app.editor.check_shades().is_empty());
        app.editor.check(6);
        wait(500);
        app.editor.go_to_line(7);
        toggle_focus();
        wait(500);
        assert!(app.editor.unfocused().is_empty());

        // Checking fades the text both ways, and can turn around midway.
        app.editor.check(6);
        app.editor.check(7);
        assert_eq!(app.editor.check_shades().len(), 2);
        let start = Instant::now();
        while !app.editor.check_shades().iter().any(|shade| (3..8).contains(shade)) {
            assert!(start.elapsed() < Duration::from_secs(5), "no fade");
            wait(5);
        }
        app.editor.check(6);
        app.editor.check(7);
        wait(500);
        assert!(app.editor.check_shades().is_empty());
        assert_eq!(app.editor.markdown(), second);

        // Zoom has steps and limits, and leaves notes alone.
        let zoom = |name: &str| gio::prelude::ActionGroupExt::activate_action(&app.window, name, None);
        let enabled = |name: &str| app.window.is_action_enabled(name);
        let before = files(&dir);
        for (name, limit) in [("zoom-in", 300), ("zoom-out", 50)] {
            for _ in 0..20 {
                zoom(name);
            }
            assert_eq!((app.editor.zoom(), app.settings.zoom()), (limit, limit));
            assert_eq!((enabled("zoom-in"), enabled("zoom-out")), (limit != 300, limit != 50));
            wait(400);
            app.editor.check_clicking();
            app.editor.check_gaps();
            assert!(app.editor.sees_cursor(), "at {limit} %");
            screenshot(&app, &format!("zoom-{limit}.png"));
        }
        // Letters between two pixels can lose their tops.
        for _ in 0..12 {
            zoom("zoom-in");
            wait(60);
            let snapshot = gtk::Snapshot::new();
            let (width, height) = (app.window.width() as f64, app.window.height() as f64);
            gtk::WidgetPaintable::new(Some(&app.window)).snapshot(&snapshot, width, height);
            let mut found = Vec::new();
            baselines(&snapshot.to_node().unwrap(), 0.0, &mut found);
            assert!(!found.is_empty());
            assert!(found.iter().all(|y| y.fract().abs() < 0.01), "{found:?}");
        }
        zoom("zoom-reset");
        assert_eq!(app.editor.zoom(), 100);
        assert_eq!(app.editor.markdown(), second);
        app.editor.save().unwrap();
        assert_eq!(files(&dir), before);
        app.window.set_default_size(420, 500);
        app.editor.select(0, 1000);
        screenshot(&app, "selected-narrow.png");
        app.editor.select(1000, 1000);
        app.window.set_default_size(720, 680);

        manager.set_color_scheme(adw::ColorScheme::ForceDark);
        app.navigation.pop();
        wait(400);
        check_color_schemes(&app);
        screenshot(&app, "list-dark.png");
        manager.set_color_scheme(adw::ColorScheme::ForceLight);
        screenshot(&app, "list-light.png");
        let row = app.list.rows.row_at_index(0).unwrap();
        assert!((65..80).contains(&row.height()), "{}", row.height());
        app.window.set_default_size(420, 500);
        screenshot(&app, "list-narrow.png");
        app.window.set_default_size(720, 680);
        manager.set_color_scheme(adw::ColorScheme::Default);

        // Reopening shows the same note and does not rewrite the file.
        let row = app.list.rows.row_at_index(0).unwrap();
        app.list.rows.emit_by_name::<()>("row-activated", &[&row]);
        assert!(app.editing());
        assert_eq!(app.editor.markdown(), second);
        app.navigation.pop();
        wait(400);

        // A failed save keeps the text and the editor open.
        fs::rename(&dir, dir.with_extension("away")).unwrap();
        fs::write(&dir, "in the way").unwrap();
        app.new_note();
        app.editor.type_text("precious");
        app.navigation.pop();
        wait(400);
        assert!(app.editing());
        assert_eq!(app.editor.shown(), "precious");
        assert_eq!(app.close(), glib::Propagation::Stop);
        app.window.visible_dialog().expect("a warning").force_close();
        fs::remove_file(&dir).unwrap();
        fs::rename(dir.with_extension("away"), &dir).unwrap();
        app.navigation.pop();
        wait(400);
        assert_eq!(files(&dir).len(), 3);

        // Undoing a delete brings the note back.
        let before = files(&dir);
        let mut notes = Store::new(dir.clone()).list().unwrap().into_iter();
        let note = notes.find(|n| n.title.contains("Trip")).unwrap();
        app.delete(&note);
        assert_eq!(files(&dir).len(), 2);
        screenshot(&app, "deleted.png");
        store::restore(&note.path, &second, note.modified).unwrap();
        assert_eq!(files(&dir), before);

        // New notes are named after their text once typing pauses, and not before.
        let e = &app.editor;
        let has = |text: &str| files(&dir).iter().any(|f| f == text);
        app.new_note();
        e.type_text("Gro");
        wait(650);
        assert_eq!(e.title(), "New Note");
        assert!(has("Gro\n"));
        e.type_text("cery");
        wait(650);
        assert_eq!(e.title(), "New Note");
        wait(700);
        assert_eq!(e.title(), "Grocery");
        assert!(has("# Grocery\n\nGrocery\n"));
        e.type_text(" list");
        wait(1200);
        assert_eq!(e.title(), "Grocery");
        assert!(has("# Grocery\n\nGrocery list\n"));

        // Renaming, or not.
        let undo = || app.window.is_action_enabled("undo");
        e.enter_title("  Shop & *more*  ");
        assert!(!undo());
        wait(100);
        let entry = e.title_width();
        assert!((200..400).contains(&entry), "{entry}");
        screenshot(&app, "renaming.png");
        e.confirm_title();
        assert!(undo());
        assert_eq!(e.title(), "Shop & *more*");
        assert!(has("# Shop & \\*more\\*\n\nGrocery list\n"));
        e.enter_title("other");
        e.cancel_title();
        e.enter_title(" ");
        e.confirm_title();
        assert_eq!(e.title(), "Shop & *more*");
        e.enter_title(&"A very long title that does not fit ".repeat(4));
        wait(100);
        assert!(e.view.grab_focus());
        wait(100);
        assert!(e.title().starts_with("A very long"));
        app.window.set_default_size(420, 500);
        screenshot(&app, "long-title.png");
        // Text can use the whole window, however large, and titles never do.
        app.window.set_default_size(1200, 680);
        wait(300);
        assert!((700..=760).contains(&e.view.width()), "{}", e.view.width());
        assert!(e.title_width() < 400);
        screenshot(&app, "margins.png");
        gio::prelude::ActionGroupExt::activate_action(&app.window, "wide", None);
        wait(300);
        assert_eq!(e.view.width(), app.window.width());
        assert!(app.settings.wide());
        screenshot(&app, "wide.png");
        app.window.set_default_size(720, 680);

        // Leaving early names a note too, and a name alone makes one.
        app.new_note();
        e.type_text("[] Short");
        app.navigation.pop();
        wait(400);
        assert!(has("# Short\n\n- [ ] Short\n"));
        app.new_note();
        e.enter_title("Empty");
        app.navigation.pop();
        wait(400);
        assert!(has("# Empty\n"));

        // Files from elsewhere only change on request.
        for (text, title, renamed) in [
            ("first\nsecond\n", "first", "# New\n\nfirst\nsecond\n"),
            ("# Old\ntext\n", "Old", "# New\ntext\n"),
            ("---\na: b\n---\n", "---", "---\na: b\n---\n"),
        ] {
            let path = dir.join("foreign.md");
            fs::write(&path, text).unwrap();
            e.open(&path).unwrap();
            app.show_editor();
            assert_eq!(e.title(), title);
            e.enter_title(title);
            e.confirm_title();
            e.save().unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
            e.enter_title("New");
            e.confirm_title();
            assert_eq!(fs::read_to_string(&path).unwrap(), renamed);
        }

        manager.set_color_scheme(adw::ColorScheme::ForceDark);
        check_nested(&app, &dir);
        app.editor.check_toolbar(wait);
        check_links(&app, &dir);
        check_sync(&app, &dir, &data.join("Trash/files"));

        // The next start uses the stored settings.
        app.settings.set_zoom(150).unwrap();
        e.open_new();
        app.show_editor();
        toggle_focus();
        assert!(app.settings.focus_mode());
        for (name, scheme) in settings::COLOR_SCHEMES.into_iter().rev() {
            app.settings.set_color_scheme(name).unwrap();
            manager.set_color_scheme(adw::ColorScheme::PreferDark);
            let next =
                App::new(&gtk_app, Store::new(dir.clone()), Settings::new(data.join("config")));
            assert_eq!(manager.color_scheme(), scheme);
            next.window.destroy();
        }
        let next = App::new(&gtk_app, Store::new(dir.clone()), Settings::new(data.join("config")));
        assert_eq!(next.editor.zoom(), 150);
        assert_eq!(next.window.action_state("wide"), Some(true.to_variant()));
        assert_eq!(next.window.action_state("focus-mode"), Some(true.to_variant()));
        next.window.present();
        let path = dir.join("focus.md");
        fs::write(&path, "one\ntwo\nthree\n").unwrap();
        next.editor.open(&path).unwrap();
        next.show_editor();
        wait(500);
        assert_eq!(next.editor.unfocused(), [1, 2]);
        gio::prelude::ActionGroupExt::activate_action(&next.window, "focus-mode", None);
        wait(500);
        assert!(next.editor.unfocused().is_empty());
        assert!(!next.settings.focus_mode());

        // Starting again brings back the window and what was open in it.
        let settled = |app: &App| {
            let start = Instant::now();
            while app.editor.is_placing() {
                assert!(start.elapsed() < Duration::from_secs(9), "never laid out");
                wait(20);
            }
        };
        let start = || {
            let settings = Settings::new(data.join("config"));
            let app = App::new(&gtk_app, Store::new(dir.clone()), settings);
            app.window.present();
            wait(500);
            settled(&app);
            app
        };
        next.window.set_default_size(800, 520);
        wait(300);
        next.window.close();
        let next = start();
        assert_eq!((next.window.width(), next.window.height()), (800, 520));
        assert!(next.editing());
        assert_eq!(next.editor.shown(), "one\ntwo\nthree");
        next.window.maximize();
        wait(500);
        assert!(next.window.width() > 800);
        next.navigation.pop();
        wait(400);
        next.window.close();
        let next = start();
        assert!(next.window.is_maximized() && !next.editing());
        let mut next = next;
        next.window.unmaximize();
        wait(500);
        assert_eq!((next.window.width(), next.window.height()), (800, 520));
        // The cursor and scroll position too, at another size and zoom as well.
        let line = "some words that take more than one line in a window this wide, or so";
        fs::write(&path, format!("{line}\n").repeat(100)).unwrap();
        next.editor.open(&path).unwrap();
        next.show_editor();
        wait(300);
        for (cursor, top, zoom, width) in
            [(0, 0, 100, 800), (30, 0, 100, 800), (3500, 3450, 100, 800), (3500, 3450, 150, 600), (10, 5000, 100, 800)]
        {
            next.editor.go_to_place((cursor, top));
            settled(&next);
            let place = next.editor.place();
            assert!(place.0 == cursor && (place.1 - top).abs() < 80, "{place:?} for {top}");
            next.settings.set_zoom(zoom).unwrap();
            next.window.set_default_size(width, 520);
            next.window.close();
            let kept = next.settings.session();
            next = start();
            let place = next.editor.place();
            assert_eq!(place.0, cursor);
            // Lines can break elsewhere, but it is the same part.
            assert!((place.1 - kept.top).abs() < 80, "{place:?} for {kept:?}");
            // Starting over and over must not move it.
            next.window.close();
            next = start();
            assert_eq!(next.editor.place(), place);
        }
        // Even if the note got shorter.
        next.window.close();
        fs::write(&path, "short\n").unwrap();
        next = start();
        assert_eq!((next.editor.shown().as_str(), next.editor.place().1), ("short", 0));
        // New notes count once they have a file, and deleted ones do not.
        next.new_note();
        next.unfocused();
        assert_eq!(next.settings.session().note, None);
        next.editor.type_text("newest");
        next.unfocused();
        let name = next.settings.session().note.expect("a saved note");
        next.window.close();
        fs::remove_file(dir.join(name)).unwrap();
        let next = start();
        assert!(!next.editing());
        next.window.destroy();

        app.window.destroy();
        assert!(data.join("Trash/files").exists());
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&data).unwrap();
    }
}
