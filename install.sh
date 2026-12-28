#!/bin/sh
# Install Tanks Manager. Defaults to a per-user install under ~/.local,
# which needs no root; pass a prefix for anything else:
#     ./install.sh                 -> ~/.local
#     sudo ./install.sh /usr/local -> system wide
set -e

PREFIX="${1:-$HOME/.local}"
SRC="$(cd "$(dirname "$0")" && pwd)"
BIN="$SRC/target/release/tanksmanager"

# Under sudo there is often no cargo, and files root builds are in the way
# afterwards: a build that is already there is used as it is.
if [ "$(id -u)" -ne 0 ] || [ ! -x "$BIN" ]; then
    if ! command -v cargo >/dev/null 2>&1; then
        echo "cargo was not found. Install Rust and the GTK 3 headers first:" >&2
        echo "  Arch:   sudo pacman -S rust gtk3 pkgconf" >&2
        echo "  Debian: sudo apt install cargo libgtk-3-dev pkg-config" >&2
        echo "  Fedora: sudo dnf install cargo gtk3-devel pkgconf" >&2
        echo "For a system wide install, run 'cargo build --release' as yourself" >&2
        echo "and then this script with sudo." >&2
        exit 1
    fi
    cargo build --release --locked --manifest-path "$SRC/Cargo.toml"
fi

echo "Installing to $PREFIX"

ICONS="$PREFIX/share/icons/hicolor/scalable/apps"
install -d "$PREFIX/bin" "$PREFIX/share/applications" \
           "$PREFIX/share/metainfo" "$ICONS"
# What the Python version left behind.
rm -rf "$PREFIX/share/tanksmanager"
install -m 755 "$BIN" "$PREFIX/bin/tanksmanager"

sed "s|^Exec=tanksmanager|Exec=$PREFIX/bin/tanksmanager|" \
    "$SRC/data/de.synthelicz.TanksManager.desktop" \
    > "$PREFIX/share/applications/de.synthelicz.TanksManager.desktop"

install -m 644 "$SRC/data/de.synthelicz.TanksManager.svg" "$ICONS/"
install -m 644 "$SRC/data/de.synthelicz.TanksManager.metainfo.xml" \
        "$PREFIX/share/metainfo/"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$PREFIX/share/applications" 2>/dev/null || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -qtf "$PREFIX/share/icons/hicolor" 2>/dev/null || true
fi

echo "Done. Run 'tanksmanager' (make sure $PREFIX/bin is on your PATH)."
