#!/bin/sh
# Install Vardis for the current user only. No administrator rights needed.
# "./install.sh --remove" takes it out again and leaves your data alone.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
bin="$HOME/.local/bin"
share="${XDG_DATA_HOME:-$HOME/.local/share}"
entry="$share/applications/Vardis.desktop"
icon="$share/icons/hicolor/256x256/apps/vardis.png"

case "${1:-}" in
    --remove)
        rm -f "$bin/vardis" "$entry" "$icon"
        echo "Vardis is removed. Your data in $share/vardis is still there."
        exit 0
        ;;
    "") ;;
    *) echo "usage: $0 [--remove]" >&2; exit 2 ;;
esac

if ! "$here/vardis" --version >/dev/null 2>&1; then
    echo "Vardis does not start on this system. It needs a 64-bit Intel or AMD" >&2
    echo "computer with glibc 2.35 or newer and the D-Bus library (libdbus-1)." >&2
    exit 1
fi
mkdir -p "$bin" "$(dirname "$entry")" "$(dirname "$icon")"
install -m 755 "$here/vardis" "$bin/vardis"
install -m 644 "$here/vardis.png" "$icon"
# Menus do not search ~/.local/bin on every desktop, so name the full path.
sed "s|^Exec=.*|Exec=\"$bin/vardis\"|" "$here/Vardis.desktop" > "$entry"
echo "Vardis is installed. Open it from your applications menu, or run $bin/vardis"
if ! PATH="$PATH:/sbin:/usr/sbin" ldconfig -p 2>/dev/null | grep -q libxkbcommon-x11; then
    echo "If its window does not open, install your system's libxkbcommon-x11 package."
fi
