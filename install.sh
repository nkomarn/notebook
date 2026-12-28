#!/bin/sh
# Builds Notebook and installs it for the current user. No root needed.
set -eu
cd "$(dirname "$0")"

if ! pkg-config --exists gtk4 libadwaita-1; then
    echo "Missing build dependencies. On Fedora, run:" >&2
    echo "  sudo dnf install gtk4-devel libadwaita-devel" >&2
    exit 1
fi

cargo build --release --locked
share="${XDG_DATA_HOME:-$HOME/.local/share}"
bin="$HOME/.local/bin"
install -Dm755 "${CARGO_TARGET_DIR:-target}/release/notebook" "$bin/notebook"
install -Dm644 data/xyz.kyta.Notebook.svg "$share/icons/hicolor/scalable/apps/xyz.kyta.Notebook.svg"
install -Dm644 data/xyz.kyta.Notebook.metainfo.xml \
    "$share/metainfo/xyz.kyta.Notebook.metainfo.xml"
# Remove the app under its former name, Notes. The notes themselves stay.
if [ -f "$share/applications/dev.local.Notes.desktop" ]; then
    rm -f "$share/applications/dev.local.Notes.desktop" "$bin/notes" \
        "$share/icons/hicolor/scalable/apps/dev.local.Notes.svg"
fi
# Desktops only look for changed icons if this folder or its cache is newer.
icons="$share/icons/hicolor"
if [ -f "$icons/icon-theme.cache" ] && command -v gtk4-update-icon-cache >/dev/null; then
    gtk4-update-icon-cache --quiet --force --ignore-theme-index "$icons" || touch "$icons"
else
    touch "$icons"
fi
mkdir -p "$share/applications"
# Use the full path, so it starts even if ~/.local/bin is not in PATH.
sed "s|^Exec=.*|Exec=\"$bin/notebook\"|" data/xyz.kyta.Notebook.desktop \
    > "$share/applications/xyz.kyta.Notebook.desktop"
echo "Installed. Open “Notebook” from your app grid, or run $bin/notebook"
