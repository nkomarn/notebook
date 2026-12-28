//! Notes on disk: one markdown file each, named after its creation time.

use crate::markdown::{self, Kind};
use gtk::{gio, glib, prelude::*};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(PartialEq)]
pub struct Note {
    pub path: PathBuf,
    pub title: String,
    pub preview: String,
    pub modified: SystemTime,
}

#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The folder with all notes, which is created if there are none yet.
    pub fn folder(&self) -> io::Result<&Path> {
        fs::create_dir_all(&self.dir)?;
        Ok(&self.dir)
    }

    /// The path of the note with this file name, if it still exists.
    pub fn find(&self, name: &str) -> Option<PathBuf> {
        // Only plain names, so nothing outside the folder is opened.
        let plain = Path::new(name).file_name().is_some_and(|file| file == name);
        Some(self.dir.join(name)).filter(|path| plain && path.is_file())
    }

    /// All readable notes, most recently changed first.
    pub fn list(&self) -> io::Result<Vec<Note>> {
        let entries = match fs::read_dir(&self.dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut notes = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let hidden = path.file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(b"."));
            if hidden || path.extension().is_none_or(|e| e != "md") {
                continue;
            }
            match read_note(&path) {
                Ok(note) => notes.push(note),
                Err(e) => eprintln!("notebook: skipping {}: {e}", path.display()),
            }
        }
        notes.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| b.path.cmp(&a.path)));
        Ok(notes)
    }

    /// Saves a brand new note and returns the path it was given.
    pub fn create(&self, text: &str) -> io::Result<PathBuf> {
        fs::create_dir_all(&self.dir)?;
        let now = glib::DateTime::now_local().and_then(|t| t.format("%Y-%m-%d-%H%M%S"));
        let stem = now.map_err(io::Error::other)?;
        let mut path = self.dir.join(format!("{stem}.md"));
        let mut n = 2;
        while path.exists() {
            path = self.dir.join(format!("{stem}-{n}.md"));
            n += 1;
        }
        save(&path, text)?;
        Ok(path)
    }
}

fn read_note(path: &Path) -> io::Result<Note> {
    let text = fs::read_to_string(path)?;
    let modified = fs::metadata(path)?.modified()?;
    // The list only shows the start of each note, so don't parse all of it.
    let end = text.match_indices('\n').nth(30).map_or(text.len(), |(i, _)| i);
    let (header, body) = markdown::split_header(&text[..end]);
    let (lines, _) = markdown::parse(&body);
    let mut shown = lines.iter().filter_map(|line| Some((line, markdown::title_from(line)?))).peekable();
    let title = header
        .map(|header| header.title)
        .or_else(|| shown.peek().map(|(_, text)| text.clone()))
        .unwrap_or_else(|| "Untitled note".into());
    // Titles often come from the first line, so don't show that twice.
    shown.next_if(|(_, text)| *text == title);
    let preview = shown.take(3).map(|(line, _)| {
        let mark = match line.kind {
            Kind::Bullet => "• ",
            Kind::Check(false) => "☐ ",
            Kind::Check(true) => "☑ ",
            _ => "",
        };
        format!("{mark}{}", line.text().trim()).chars().take(200).collect::<String>()
    });
    let preview = preview.collect::<Vec<_>>().join("  ");
    Ok(Note { path: path.to_path_buf(), title, preview, modified })
}

pub fn load(path: &Path) -> io::Result<String> {
    fs::read_to_string(path)
}

/// Like `load`, but a missing file is not an error.
pub fn load_if_exists(path: &Path) -> io::Result<Option<String>> {
    match load(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Replaces the file in one step, so a crash never leaves half a note behind.
pub fn save(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = path.with_file_name(format!(".{name}.tmp"));
    let result = File::create(&temporary)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub fn trash(path: &Path) -> Result<(), glib::Error> {
    gio::File::for_path(path).trash(gio::Cancellable::NONE)
}

/// Puts another version of a note in the trash. Restoring it from there gives a
/// separate note.
pub fn trash_copy(path: &Path, text: &str) -> io::Result<()> {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut copy = path.with_file_name(format!("{stem}-other.md"));
    let mut n = 2;
    while copy.exists() {
        copy = path.with_file_name(format!("{stem}-other-{n}.md"));
        n += 1;
    }
    save(&copy, text)?;
    trash(&copy).map_err(|e| {
        let _ = fs::remove_file(&copy);
        io::Error::other(e.to_string())
    })
}

/// Brings back a trashed note with its old date, so it keeps its place.
pub fn restore(path: &Path, text: &str, modified: SystemTime) -> io::Result<()> {
    save(path, text)?;
    File::options().write(true).open(path)?.set_modified(modified)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_list_save_restore() {
        let dir = std::env::temp_dir().join(format!("notes-store-{}", std::process::id()));
        let store = Store::new(dir.clone());
        assert!(store.list().unwrap().is_empty());
        assert!(!dir.exists());
        assert!(store.folder().unwrap().is_dir());

        let a = store.create("# First\n\n- [ ] milk\n").unwrap();
        let b = store.create("# **Second**\n").unwrap();
        assert_ne!(a, b);
        let name = a.file_name().unwrap().to_str().unwrap();
        assert_eq!(store.find(name), Some(a.clone()));
        let outside = format!("../{}/{name}", dir.file_name().unwrap().to_str().unwrap());
        for name in ["gone.md", "", "..", outside.as_str(), a.to_str().unwrap()] {
            assert_eq!(store.find(name), None, "{name}");
        }
        fs::write(dir.join("binary.md"), [0xff, 0xfe]).unwrap();
        fs::write(dir.join("other.txt"), "x").unwrap();

        restore(&a, "# First\n\n- [ ] milk\n", SystemTime::UNIX_EPOCH).unwrap();
        let notes = store.list().unwrap();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].title, "Second");
        assert_eq!((notes[1].title.as_str(), notes[1].preview.as_str()), ("First", "☐ milk"));

        for (text, title, preview) in [
            ("# Milk\n\n- [ ] Milk\n- eggs\n", "Milk", "• eggs"),
            ("# Shopping\n\nMilk\neggs\n", "Shopping", "Milk  eggs"),
            ("\n- [ ] Milk\neggs\n", "Milk", "eggs"),
            ("", "Untitled note", ""),
        ] {
            fs::write(&b, text).unwrap();
            let note = read_note(&b).unwrap();
            assert_eq!((note.title.as_str(), note.preview.as_str()), (title, preview));
        }

        save(&b, "changed\n").unwrap();
        assert_eq!(load(&b).unwrap(), "changed\n");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 4, "no temporary files left");
        fs::remove_dir_all(dir).unwrap();
    }
}
