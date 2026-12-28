//! Settings that outlive a run, in a small key file.

use crate::store;
use gtk::glib;
use std::io;
use std::path::PathBuf;

/// Zoom levels in percent.
const ZOOMS: [i32; 13] = [50, 60, 70, 80, 90, 100, 110, 125, 150, 175, 200, 250, 300];
pub const DEFAULT_ZOOM: i32 = 100;

/// The choices between light and dark, by the names they are stored under. The
/// first is the default, and follows the system.
pub const COLOR_SCHEMES: [(&str, adw::ColorScheme); 3] = [
    ("system", adw::ColorScheme::Default),
    ("light", adw::ColorScheme::ForceLight),
    ("dark", adw::ColorScheme::ForceDark),
];

pub fn zoom_in(zoom: i32) -> Option<i32> {
    ZOOMS.into_iter().find(|z| *z > zoom)
}

pub fn zoom_out(zoom: i32) -> Option<i32> {
    ZOOMS.into_iter().rev().find(|z| *z < zoom)
}

/// How the app looked when it was last used.
#[derive(Clone, PartialEq, Debug)]
pub struct Session {
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
    /// File name of the open note, or None for the note list.
    pub note: Option<String>,
    /// Where the cursor is in it, and which text is at the top of the window.
    /// Both are counted in characters.
    pub cursor: i32,
    pub top: i32,
}

const DEFAULT_SIZE: (i32, i32) = (720, 680);
/// Larger sizes than this can only be mistakes.
const MAX_SIZE: i32 = 16384;

pub struct Settings {
    file: PathBuf,
}

impl Settings {
    pub fn new(dir: PathBuf) -> Self {
        Self { file: dir.join("settings.ini") }
    }

    pub fn zoom(&self) -> i32 {
        let zoom = self.read().integer("editor", "zoom").unwrap_or(DEFAULT_ZOOM);
        zoom.clamp(ZOOMS[0], ZOOMS[ZOOMS.len() - 1])
    }

    pub fn set_zoom(&self, zoom: i32) -> io::Result<()> {
        self.update(|keys| keys.set_integer("editor", "zoom", zoom))
    }

    /// Whether text uses the full width of the window.
    pub fn wide(&self) -> bool {
        self.read().boolean("editor", "wide").unwrap_or(false)
    }

    pub fn set_wide(&self, wide: bool) -> io::Result<()> {
        self.update(|keys| keys.set_boolean("editor", "wide", wide))
    }

    /// Whether all lines but the current one are gray.
    pub fn focus_mode(&self) -> bool {
        self.read().boolean("editor", "focus-mode").unwrap_or(false)
    }

    pub fn set_focus_mode(&self, on: bool) -> io::Result<()> {
        self.update(|keys| keys.set_boolean("editor", "focus-mode", on))
    }

    /// The name of one of the `COLOR_SCHEMES`.
    pub fn color_scheme(&self) -> &'static str {
        let stored = self.read().string("window", "color-scheme").unwrap_or_default();
        let known = COLOR_SCHEMES.iter().find(|(name, _)| *name == stored);
        known.unwrap_or(&COLOR_SCHEMES[0]).0
    }

    pub fn set_color_scheme(&self, name: &str) -> io::Result<()> {
        self.update(|keys| keys.set_string("window", "color-scheme", name))
    }

    pub fn session(&self) -> Session {
        let keys = self.read();
        let size = |key, default| {
            let size = keys.integer("window", key).ok();
            size.filter(|size| (1..=MAX_SIZE).contains(size)).unwrap_or(default)
        };
        Session {
            width: size("width", DEFAULT_SIZE.0),
            height: size("height", DEFAULT_SIZE.1),
            maximized: keys.boolean("window", "maximized").unwrap_or(false),
            note: keys.string("window", "note").ok().map(Into::into),
            cursor: keys.integer("window", "cursor").unwrap_or(0).max(0),
            top: keys.integer("window", "top").unwrap_or(0).max(0),
        }
    }

    pub fn set_session(&self, session: &Session) -> io::Result<()> {
        if self.session() == *session {
            return Ok(());
        }
        self.update(|keys| {
            keys.set_integer("window", "width", session.width);
            keys.set_integer("window", "height", session.height);
            keys.set_boolean("window", "maximized", session.maximized);
            keys.set_integer("window", "cursor", session.cursor);
            keys.set_integer("window", "top", session.top);
            match &session.note {
                Some(note) => keys.set_string("window", "note", note),
                // Fails if there was none before.
                None => drop(keys.remove_key("window", "note")),
            }
        })
    }

    /// Changes some of the stored settings.
    fn update(&self, change: impl FnOnce(&glib::KeyFile)) -> io::Result<()> {
        let keys = self.read();
        change(&keys);
        store::save(&self.file, &keys.to_data())
    }

    /// The stored settings, or none if the file is missing or damaged.
    fn read(&self) -> glib::KeyFile {
        let keys = glib::KeyFile::new();
        let _ = keys.load_from_file(&self.file, glib::KeyFileFlags::KEEP_COMMENTS);
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn settings_are_stored() {
        let dir = std::env::temp_dir().join(format!("notes-settings-{}", std::process::id()));
        let settings = Settings::new(dir.clone());
        assert_eq!(settings.zoom(), 100);
        settings.set_zoom(150).unwrap();
        assert_eq!(Settings::new(dir.clone()).zoom(), 150);
        for (text, zoom) in [
            ("garbage", 100),
            ("[editor]\nzoom=big\n", 100),
            ("[editor]\nzoom=9999\n", 300),
            ("[editor]\nzoom=-5\n", 50),
        ] {
            fs::write(dir.join("settings.ini"), text).unwrap();
            assert_eq!(settings.zoom(), zoom, "{text}");
        }
        assert!(!settings.wide());
        settings.set_wide(true).unwrap();
        settings.set_zoom(90).unwrap();
        assert_eq!((settings.zoom(), settings.wide()), (90, true));
        assert!(!settings.focus_mode());
        settings.set_focus_mode(true).unwrap();
        assert_eq!((settings.zoom(), settings.wide(), settings.focus_mode()), (90, true, true));
        for (name, _) in COLOR_SCHEMES {
            settings.set_color_scheme(name).unwrap();
            assert_eq!((settings.color_scheme(), settings.zoom()), (name, 90));
        }
        settings.set_color_scheme("pink").unwrap();
        assert_eq!(settings.color_scheme(), "system");
        let default =
            Session { width: 720, height: 680, maximized: false, note: None, cursor: 0, top: 0 };
        assert_eq!(settings.session(), default);
        let note = Some("a; b=é .md".to_string());
        let session =
            Session { width: 900, height: 500, maximized: true, note, cursor: 12, top: 3 };
        settings.set_session(&session).unwrap();
        assert_eq!((settings.session(), settings.zoom()), (session.clone(), 90));
        settings.set_session(&Session { note: None, ..session.clone() }).unwrap();
        assert_eq!(settings.session().note, None);
        fs::write(dir.join("settings.ini"), "[window]\nwidth=0\nheight=99999999\ncursor=-1\ntop=x\n").unwrap();
        assert_eq!(settings.session(), default);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn zoom_steps() {
        assert_eq!((zoom_in(100), zoom_out(100)), (Some(110), Some(90)));
        assert_eq!((zoom_in(105), zoom_out(105)), (Some(110), Some(100)));
        assert_eq!((zoom_in(300), zoom_out(50)), (None, None));
    }
}
