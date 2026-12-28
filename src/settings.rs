//! Settings that outlive a run, in a small key file.

use crate::store;
use gtk::glib;
use std::io;
use std::path::PathBuf;

/// Zoom levels in percent.
const ZOOMS: [i32; 13] = [50, 60, 70, 80, 90, 100, 110, 125, 150, 175, 200, 250, 300];
pub const DEFAULT_ZOOM: i32 = 100;

pub fn zoom_in(zoom: i32) -> Option<i32> {
    ZOOMS.into_iter().find(|z| *z > zoom)
}

pub fn zoom_out(zoom: i32) -> Option<i32> {
    ZOOMS.into_iter().rev().find(|z| *z < zoom)
}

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
        let keys = self.read();
        keys.set_integer("editor", "zoom", zoom);
        store::save(&self.file, &keys.to_data())
    }

    /// Whether text uses the full width of the window.
    pub fn wide(&self) -> bool {
        self.read().boolean("editor", "wide").unwrap_or(false)
    }

    pub fn set_wide(&self, wide: bool) -> io::Result<()> {
        let keys = self.read();
        keys.set_boolean("editor", "wide", wide);
        store::save(&self.file, &keys.to_data())
    }

    /// Whether all lines but the current one are gray.
    pub fn focus_mode(&self) -> bool {
        self.read().boolean("editor", "focus-mode").unwrap_or(false)
    }

    pub fn set_focus_mode(&self, on: bool) -> io::Result<()> {
        let keys = self.read();
        keys.set_boolean("editor", "focus-mode", on);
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
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn zoom_steps() {
        assert_eq!((zoom_in(100), zoom_out(100)), (Some(110), Some(90)));
        assert_eq!((zoom_in(105), zoom_out(105)), (Some(110), Some(100)));
        assert_eq!((zoom_in(300), zoom_out(50)), (None, None));
    }
}
