<img src="data/xyz.kyta.Notebook.svg" alt="" width="96">

# Notebook

A memory-conscious notetaking app for Linux, built with GTK4 and libadwaita.

Your notes are plain Markdown files in a normal folder. There is no database, no
account and no proprietary format, so you can read them with any text editor,
back them up like any other files, and take them with you if you ever switch to
another app.

<img src="data/screenshot.png" alt="A note with a checklist open in Notebook" width="720">

## Made with AI

All of the code in this app was written by AI (Claude, by Anthropic). I steered
the design decisions, but I did not write the code and claim no credit for it.

## Features

- Bold, italic and underlined text, links, bullet and numbered lists, and
  checklists, which can be nested
- Saves as you type
- Focus mode, which grays out everything but the current line
- Adjustable zoom, and optional full-width text
- Follows the system's light or dark style, monospace font and clock format

## Install

Notebook is built from source. You need Rust 1.92 or newer, GTK 4.16 or newer,
and libadwaita 1.6 or newer.

    sudo dnf install cargo gtk4-devel libadwaita-devel   # Fedora
    git clone https://github.com/nkomarn/notebook.git
    cd notebook
    ./install.sh

This installs the app for your user only, in `~/.local`. To update,
run `git pull` and `./install.sh` again.

## Use

| Keys | Action |
|---|---|
| Ctrl+N | New note |
| Ctrl+B / I / U | Bold, italic, underline |
| Ctrl+K | Link the selected text, or edit the link at the cursor |
| Ctrl+click | Open a link |
| Ctrl+Z / Ctrl+Shift+Z | Undo, redo |
| Ctrl+Shift+F | Focus mode |
| Ctrl+Plus / Minus / 0 | Zoom in, out, reset |
| Tab / Shift+Tab | Nest a list item in the one above, or move it back out |
| Ctrl+Enter | Tick or untick the current checklist item |
| `- `, `1. `, `[] ` at the start of a line | Start a list |

A new note is named after its first line. Click the title at the top to rename it.
Enter continues a list; Enter on an empty item ends it, or moves a nested item out.

## Your notes

Each note is one `.md` file in `~/.local/share/notebook`, with its title as the
heading on the first line. The folder button above the note list opens it in your
file manager. Deleted notes go to the system trash.

The files are standard Markdown, plus `<u>` for underline, which Markdown lacks.
Syntax the editor has no visual form for (images, code, tables) is shown as text
and kept as is.

Zoom, full width and focus mode apply to all notes and are remembered, as are the
window size and your place in the note that was open. These settings are stored
separately, in `~/.config/notebook/settings.ini`.

## Backup and sync

Notebook intentionally has no sync or backup of its own. That keeps it light, and
tools that already do this well work with any folder:

- [Syncthing](https://syncthing.net) keeps the folder in sync between devices.
- [Git](https://git-scm.com) gives you history, and a remote copy if you want one.

If another program changes the note you have open, Notebook loads the new version.
If you have unsaved changes of your own, it asks which version to keep, and moves
the other one to the system trash.

When a note is changed on two devices while they are offline, Syncthing keeps both
versions. The extra one shows up in Notebook as a separate note, from a file with
`sync-conflict` in its name.

## Memory use

With a note open, Notebook uses about 57 MB of memory (RSS), much of it libraries
shared with other GTK apps. Counting only its share of those, it is about 24 MB
(PSS). This was measured on Fedora 45 with GTK 4.24, and will vary by system.

Most of the savings come from drawing without the GPU, since graphics drivers can
take more memory than the app itself. Notebook also returns unused memory to the
system when its window is not in focus.

If drawing feels slow, for example on a very large screen, start it with
`GSK_RENDERER=vulkan` or `GSK_RENDERER=gl` to use the GPU instead.

## Develop

`cargo run` starts the app, with your real notes. `cargo test` runs the tests, on
notes of their own. The interface test needs a display and briefly opens a window,
so avoid typing while it runs. Set `NOTES_SCREENSHOTS` to an existing folder to
save pictures of each screen there.

## License

[MIT](LICENSE)
