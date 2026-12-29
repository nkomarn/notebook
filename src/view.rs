//! A text view that draws checkboxes over the characters tagged as such, and
//! its own underlines.
//!
//! The characters stay in the text, invisible, so that everything else can
//! treat a checkbox as text.

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk};
use std::cell::{Cell, OnceCell, RefCell};

/// Sizes at 100 % zoom, the same as Adwaita's check buttons.
const BOX_SIZE: f32 = 20.0;
const RADIUS: f32 = 6.0;
const BORDER: f32 = 2.0;
const PADDING: f32 = 3.0;
/// From the baseline of the text to the line under it. Fonts put it closer.
const UNDERLINE_GAP: f32 = 3.0;

/// What the text on screen depends on, other than the blinking cursor.
#[derive(Clone, PartialEq)]
pub struct Look {
    version: u32,
    visible: gdk::Rectangle,
    height: f64,
    font: Option<gtk::pango::FontDescription>,
    color: gdk::RGBA,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct NoteView {
        pub check: OnceCell<gtk::TextTag>,
        pub faint: OnceCell<Vec<(gtk::TextTag, f64)>>,
        pub underlined: OnceCell<Vec<gtk::TextTag>>,
        pub scale: Cell<f32>,
        /// Counts changes to the text and its tags.
        pub version: Cell<u32>,
        pub look: RefCell<Option<Look>>,
        pub repaints: Cell<u32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for NoteView {
        const NAME: &'static str = "NotebookNoteView";
        type Type = super::NoteView;
        type ParentType = gtk::TextView;
    }

    impl ObjectImpl for NoteView {
        fn constructed(&self) {
            self.parent_constructed();
            self.scale.set(1.0);
            let style = adw::StyleManager::default();
            let view = self.obj().downgrade();
            let redraw = move |_: &adw::StyleManager| {
                if let Some(view) = view.upgrade() {
                    view.queue_draw();
                }
            };
            style.connect_accent_color_rgba_notify(redraw.clone());
            style.connect_dark_notify(redraw.clone());
            style.connect_high_contrast_notify(redraw);
        }
    }

    impl WidgetImpl for NoteView {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            // GTK measures changed lines right before it draws the text, which is
            // after the layer with the checkboxes. If it didn't get to that
            // earlier, they would stay where they were before the change. So have
            // it draw once for nothing first.
            let version = self.look.borrow().as_ref().map(|look| look.version);
            if version != Some(self.version.get()) {
                self.parent_snapshot(&gtk::Snapshot::new());
            }
            self.parent_snapshot(snapshot);
        }
    }

    impl TextViewImpl for NoteView {
        fn snapshot_layer(&self, layer: gtk::TextViewLayer, snapshot: gtk::Snapshot) {
            self.parent_snapshot_layer(layer, snapshot.clone());
            match layer {
                // Below the cursor, which would be hidden otherwise.
                gtk::TextViewLayer::BelowText => self.obj().draw_checks(&snapshot),
                // Above selections, which would hide them.
                gtk::TextViewLayer::AboveText => {
                    for (area, color) in self.obj().underlines() {
                        snapshot.append_color(&color, &area);
                    }
                    self.obj().repaint_text(&snapshot);
                }
                _ => {}
            }
        }
    }
}

glib::wrapper! {
    pub struct NoteView(ObjectSubclass<imp::NoteView>)
        @extends gtk::TextView, gtk::Widget,
        @implements gtk::Accessible, gtk::AccessibleText, gtk::Buildable,
            gtk::ConstraintTarget, gtk::Scrollable;
}

impl NoteView {
    /// Shows `buffer`, with a checkbox for each character tagged `check`. The
    /// tags in `faint` give theirs an opacity.
    pub fn new(
        buffer: &gtk::TextBuffer,
        check: &gtk::TextTag,
        faint: Vec<(gtk::TextTag, f64)>,
    ) -> Self {
        let view: Self = glib::Object::builder().property("buffer", buffer).build();
        view.imp().check.set(check.clone()).expect("only set here");
        view.imp().faint.set(faint).expect("only set here");

        let weak = view.downgrade();
        let changed = move || {
            if let Some(view) = weak.upgrade() {
                let version = &view.imp().version;
                version.set(version.get().wrapping_add(1));
            }
        };
        let f = changed.clone();
        buffer.connect_changed(move |_| f());
        let f = changed.clone();
        buffer.connect_apply_tag(move |_, _, _, _| f());
        let f = changed.clone();
        buffer.connect_remove_tag(move |_, _, _, _| f());
        buffer.tag_table().connect_tag_changed(move |_, _, _| changed());
        view
    }

    /// Draws a line under all text with one of these tags.
    pub fn set_underlined(&self, tags: Vec<gtk::TextTag>) {
        self.imp().underlined.set(tags).expect("only set once");
    }

    /// The visible underlines and their colors, in buffer coordinates.
    pub fn underlines(&self) -> Vec<(graphene::Rect, gdk::RGBA)> {
        let mut found = Vec::new();
        let Some(tags) = self.imp().underlined.get() else { return found };
        let scale = self.imp().scale.get();
        let thickness = scale.round().max(1.0);
        let visible = self.visible_rect();
        let bottom = visible.y() + visible.height();
        let (mut at, _) = self.line_at_y(visible.y());
        while self.line_yrange(&at).0 <= bottom {
            let mut next = at;
            let more = next.forward_to_tag_toggle(None::<&gtk::TextTag>);
            if !tags.iter().any(|tag| at.has_tag(tag)) {
                if !more {
                    break;
                }
                at = next;
                continue;
            }
            let colored = at.tags().into_iter().rev().find(|tag| tag.is_foreground_set());
            let color = colored.and_then(|tag| tag.foreground_rgba());
            let color = color.unwrap_or_else(|| self.color());
            // One line for each row that the text is wrapped to.
            let mut row: Option<(gdk::Rectangle, f32)> = None;
            let mut add = |row: Option<(gdk::Rectangle, f32)>| {
                if let Some((area, baseline)) = row {
                    // Whole pixels keep the edges sharp.
                    let y = (baseline + UNDERLINE_GAP * scale).round();
                    let (x, width) = (area.x() as f32, area.width() as f32);
                    found.push((graphene::Rect::new(x, y, width, thickness), color));
                }
            };
            while at < next {
                let area = self.iter_location(&at);
                if area.y() > bottom {
                    break;
                }
                // Not under the space where a line is wrapped.
                let mut after = at;
                after.forward_char();
                let wrapped = at.char() == ' ' && self.starts_display_line(&after);
                if !wrapped && !at.ends_line() {
                    row = match row {
                        Some((whole, baseline)) if whole.y() == area.y() => {
                            Some((whole.union(&area), baseline))
                        }
                        old => {
                            add(old);
                            Some((area, self.baseline(&at, &area)))
                        }
                    };
                }
                at = after;
            }
            add(row);
            if !more || at < next {
                break;
            }
        }
        found
    }

    /// Where the letters of the row with this character stand. `area` is that of
    /// the character.
    fn baseline(&self, at: &gtk::TextIter, area: &gdk::Rectangle) -> f32 {
        let context = self.pango_context();
        let metrics = context.metrics(None, None);
        let pixels = |size: i32| size as f32 / gtk::pango::SCALE as f32;
        let mut ascent = pixels(metrics.ascent());
        if (pixels(metrics.height()) - area.height() as f32).abs() >= 1.0 {
            // Characters from another font, such as emoji, made the row taller.
            let (mut start, mut end) = (*at, *at);
            self.backward_display_line_start(&mut start);
            self.forward_display_line_end(&mut end);
            let text = self.buffer().text(&start, &end, true);
            ascent = pixels(self.create_pango_layout(Some(&text)).baseline());
        }
        area.y() as f32 + ascent
    }

    /// Makes GTK draw all visible text again if any of it looks different.
    ///
    /// On its own, GTK only redraws the area that the changed letters should
    /// cover. Font hinting can move their edges a pixel further, which would
    /// leave traces of the old text there. An invisible rectangle that changes
    /// along with the text covers these edges too.
    fn repaint_text(&self, snapshot: &gtk::Snapshot) {
        let imp = self.imp();
        let visible = self.visible_rect();
        let look = Look {
            version: imp.version.get(),
            visible,
            height: self.vadjustment().map_or(0.0, |adjustment| adjustment.upper()),
            font: self.pango_context().font_description(),
            color: self.color(),
        };
        if imp.look.borrow().as_ref() != Some(&look) {
            imp.look.replace(Some(look));
            imp.repaints.set(imp.repaints.get().wrapping_add(1));
        }
        // Different colors, but both fully transparent.
        let color = if imp.repaints.get() % 2 == 0 { gdk::RGBA::BLACK } else { gdk::RGBA::WHITE };
        let area = graphene::Rect::new(
            visible.x() as f32,
            visible.y() as f32,
            visible.width() as f32,
            visible.height() as f32,
        );
        snapshot.append_node(gsk::ColorNode::new(&color.with_alpha(0.0), &area));
    }

    pub fn set_scale(&self, scale: f32) {
        self.imp().scale.set(scale);
        self.queue_draw();
    }

    /// Where the checkbox of the line starting at `at` is, in buffer coordinates.
    pub fn check_area(&self, at: &gtk::TextIter) -> Option<graphene::Rect> {
        let at = &crate::editor::mark_of(at);
        if !at.has_tag(self.imp().check.get()?) {
            return None;
        }
        let x = self.iter_location(at).x() as f32;
        // The character itself can be from another font, so center on the space
        // after it.
        let mut after = *at;
        after.forward_char();
        let text = self.iter_location(&after);
        let size = BOX_SIZE * self.imp().scale.get();
        // Whole pixels keep the edges sharp.
        let y = text.y() as f32 + (text.height() as f32 - size) / 2.0;
        Some(graphene::Rect::new(x, y.round(), size, size))
    }

    #[cfg(test)]
    pub fn repaints(&self) -> u32 {
        self.imp().repaints.get()
    }

    fn draw_checks(&self, snapshot: &gtk::Snapshot) {
        let visible = self.visible_rect();
        let (mut at, _) = self.line_at_y(visible.y());
        loop {
            if let Some(area) = self.check_area(&at) {
                let mut faint = self.imp().faint.get().into_iter().flatten();
                let opacity = faint.find(|(tag, _)| at.has_tag(tag)).map_or(1.0, |(_, o)| *o);
                // Takes an extra surface, so only where needed.
                if opacity < 1.0 {
                    snapshot.push_opacity(opacity);
                }
                self.draw_check(snapshot, &area, crate::editor::mark_of(&at).char() == '☑');
                if opacity < 1.0 {
                    snapshot.pop();
                }
            }
            if !at.forward_line() || self.line_yrange(&at).0 > visible.y() + visible.height() {
                break;
            }
        }
    }

    fn draw_check(&self, snapshot: &gtk::Snapshot, area: &graphene::Rect, checked: bool) {
        let scale = self.imp().scale.get();
        let style = adw::StyleManager::default();
        let outline = gsk::RoundedRect::from_rect(*area, RADIUS * scale);
        if !checked {
            let color = self.color();
            let strength = if style.is_high_contrast() { 0.5 } else { 0.15 };
            let color = color.with_alpha(color.alpha() * strength);
            snapshot.append_border(&outline, &[BORDER * scale; 4], &[color; 4]);
            return;
        }
        snapshot.push_rounded_clip(&outline);
        snapshot.append_color(&style.accent_color_rgba(), area);
        snapshot.pop();

        let tick = gsk::PathBuilder::new();
        let point = |x: f32, y: f32| {
            (area.x() + (PADDING + x) * scale, area.y() + (PADDING + y) * scale)
        };
        let ((x1, y1), (x2, y2), (x3, y3)) = (point(2.0, 7.0), point(6.0, 11.0), point(12.0, 3.0));
        tick.move_to(x1, y1);
        tick.line_to(x2, y2);
        tick.line_to(x3, y3);
        let stroke = gsk::Stroke::new(2.0 * scale);
        stroke.set_line_cap(gsk::LineCap::Round);
        stroke.set_line_join(gsk::LineJoin::Round);
        snapshot.append_stroke(&tick.to_path(), &stroke, &gdk::RGBA::WHITE);
    }
}
