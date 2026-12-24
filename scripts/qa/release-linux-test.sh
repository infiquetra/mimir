#!/usr/bin/env bash
# Install, open and remove the Linux downloads the way a player would. Uses a
# private virtual screen and a throwaway home folder, never a real desktop.
set -euo pipefail
[[ $# = 3 ]] || { echo "usage: $0 TAG DOWNLOADS SCREENSHOTS" >&2; exit 2; }
[[ "$(uname -s)" = Linux ]] || { echo "run this on Linux" >&2; exit 2; }
version=${1#vardis-v}
downloads=$(cd "$2" && pwd)
mkdir -p "$3"
shots=$(cd "$3" && pwd)
work=$(mktemp -d)
app=
cleanup() {
    [[ -z "$app" ]] || kill "$app" 2>/dev/null || true
    rm -rf -- "$work"
}
trap cleanup EXIT
fail() { echo "[qa] $*" >&2; exit 1; }
as_root() { if [[ "$(id -u)" = 0 ]]; then "$@"; else sudo "$@"; fi; }

# Open the offline demo, wait for its window, and check that it drew something.
opens() {
    local program=$1 shot=$2 window='' colours
    env HOME="$work/home" XDG_RUNTIME_DIR="$work/run" "$program" --demo --view fittings >"$work/log" 2>&1 &
    app=$!
    for _ in $(seq 60); do
        kill -0 "$app" 2>/dev/null || { tail -n 30 "$work/log" >&2; fail "$program closed by itself"; }
        window=$(xdotool search --onlyvisible --name '^Vardis' 2>/dev/null | head -n 1) || true
        [[ -z "$window" ]] || break
        sleep 1
    done
    [[ -n "$window" ]] || { tail -n 30 "$work/log" >&2; fail "$program opened no window"; }
    xprop -id "$window" WM_CLASS | grep -q '"Vardis"' || fail "the menu entry would not match its window"
    for _ in $(seq 30); do
        import -window "$window" "$shots/$shot.png"
        colours=$(identify -format %k "$shots/$shot.png")
        [[ "$colours" -lt 500 ]] || break
        sleep 1
    done
    [[ "$colours" -ge 500 ]] || fail "$program drew an empty window ($colours colours)"
    kill -0 "$app" || fail "$program closed after opening"
    kill "$app"
    wait "$app" 2>/dev/null || true
    app=
    echo "[qa] $shot opened and drew $colours colours"
}

if [[ -z "${VARDIS_QA_SCREEN:-}" ]]; then
    export VARDIS_QA_SCREEN=1
    trap - EXIT
    rm -rf -- "$work"
    exec xvfb-run -a -s '-screen 0 1440x900x24' "$0" "vardis-v$version" "$downloads" "$shots"
fi
unset WAYLAND_DISPLAY
mkdir -p "$work/home" "$work/unpacked"
mkdir -m 700 "$work/run"

# First, while nothing else has added the libraries the package must bring.
as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y "$downloads/vardis_${version}_amd64.deb"
[[ "$(vardis --version)" == "Vardis $version (git "*")" ]] || fail "wrong installed version"
opens /usr/bin/vardis debian
as_root env DEBIAN_FRONTEND=noninteractive apt-get remove -y vardis
[[ ! -e /usr/bin/vardis && ! -e /usr/share/applications/Vardis.desktop ]] || fail "package removal left files behind"

# apt keeps those libraries, so this now looks like an ordinary Linux desktop.
tar -C "$work/unpacked" -xzf "$downloads/Vardis-$version-linux-x86_64.tar.gz"
folder="$work/unpacked/Vardis-$version-linux-x86_64"
[[ "$("$folder/vardis" --version)" == "Vardis $version (git "*")" ]] || fail "wrong version"
[[ -s "$folder/LICENSE.txt" && -s "$folder/THIRD-PARTY-LICENSES.txt" ]] || fail "missing licences"
opens "$folder/vardis" portable

env -u XDG_DATA_HOME HOME="$work/home" "$folder/install.sh"
entry="$work/home/.local/share/applications/Vardis.desktop"
grep -Fxq "Exec=\"$work/home/.local/bin/vardis\"" "$entry" || fail "the menu entry starts the wrong program"
opens "$work/home/.local/bin/vardis" installed
mkdir -p "$work/home/.local/share/vardis"
echo keep > "$work/home/.local/share/vardis/mine"
env -u XDG_DATA_HOME HOME="$work/home" "$folder/install.sh" --remove
[[ ! -e "$entry" && ! -e "$work/home/.local/bin/vardis" ]] || fail "removal left files behind"
[[ "$(cat "$work/home/.local/share/vardis/mine")" = keep ]] || fail "removal touched the player's data"
echo "[qa] Linux downloads install, open and come out cleanly"
