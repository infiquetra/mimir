#!/usr/bin/env bash
# Tier 2 capture runs inside an allowlisted macOS guest, with the demo app
# and guest lock owned by the same remote shell.
set -euo pipefail

usage() {
    echo "usage: $0 [--host macos-test-02|macos-test-03] [--dry-run] [--hud-pill|--multibox-strip] [--view NAME] [--window-size WxH] [--app LOCAL_BUNDLE] [--out-dir DIR] [--git-sha SHA] [--git-branch BRANCH]" >&2
    echo 'Guest selection checks VARDIS_UTM_HOST, ALIDADE_UTM_HOST and UTM_HOST in order, then uses macos-test-03.' >&2
}

refuse() { echo "[UTM-SMOKE] refusing $*" >&2; exit 2; }

host="${VARDIS_UTM_HOST:-${ALIDADE_UTM_HOST:-${UTM_HOST:-macos-test-03}}}"
dry_run=0
hud_pill=0
multibox=0
view=dashboard
window_size=1440x900
app_path=""
out_dir=/tmp/vardis-utm-smoke
git_sha=""
git_branch=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --dry-run) dry_run=1; shift ;;
        --hud-pill) hud_pill=1; shift ;;
        --multibox-strip) multibox=1; shift ;;
        --window-size=*) window_size="${1#*=}"; shift ;;
        --host|--view|--window-size|--app|--out-dir|--git-sha|--git-branch)
            [[ $# -ge 2 && -n $2 && $2 != --* ]] || { usage; exit 2; }
            case "$1" in
                --host) host="$2" ;;
                --view) view="$2" ;;
                --window-size) window_size="$2" ;;
                --app) app_path="$2" ;;
                --out-dir) out_dir="$2" ;;
                --git-sha) git_sha="$2" ;;
                --git-branch) git_branch="$2" ;;
            esac
            shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) usage; refuse "unknown argument '$1'" ;;
    esac
done

case "$view" in
    dashboard|characters|char|skills|skill|wallet|assets|asset|market|industry|planets|pi|fittings|fitting|settings|exploration|explore|pantry|mining|corporation|corp|starmap|star-map|map|combat-aar|aar|combat|intel) ;;
    *) refuse "view '$view': not a known view name" ;;
esac
if [[ "$window_size" =~ ^([0-9]{1,4})[xX]([0-9]{1,4})$ ]]; then
    width=$((10#${BASH_REMATCH[1]}))
    height=$((10#${BASH_REMATCH[2]}))
    ((width >= 640 && width <= 3840 && height >= 480 && height <= 2160)) ||
        refuse "window size '$window_size': expected 640–3840 x 480–2160"
else
    refuse "window size '$window_size': expected WxH"
fi
window_size="${width}x${height}"

local_name="$(uname -n)"
case "$host" in
    "$local_name"|"${local_name%.local}") refuse "host target '$host': names the local machine" ;;
    macos-test-02|macos-test-03) ;;
    *) refuse "host target '$host': allowlist is macos-test-02|macos-test-03" ;;
esac

if [ "$hud_pill" = 1 ] || [ "$multibox" = 1 ]; then
    [ "$host" = macos-test-03 ] || refuse "flight overlay checks require macos-test-03"
    [ "$hud_pill" != "$multibox" ] || refuse "run one flight overlay check at a time"
fi
if [ "$multibox" = 1 ]; then
    view=settings
fi
if [ "$host" = macos-test-02 ]; then
    lock_path="${ALIDADE_HEIMDALL_LOCK_PATH:-$HOME/native-test-workspace/infiquetra-company/.guest-runner.lock}"
    python3 - "$lock_path" <<'PY'
import fcntl
import sys

path = sys.argv[1]
try:
    with open(path, "rb") as lock:
        fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
except FileNotFoundError:
    pass
except BlockingIOError:
    sys.exit(f"[UTM-SMOKE] refusing macos-test-02: Heimdall's guest lock is held ({path})")
except OSError as exc:
    sys.exit(f"[UTM-SMOKE] cannot verify Heimdall's guest lock: {exc}")
PY
fi

guest="$host.local"
script_dir="$(cd "$(dirname "$0")" && pwd)"
git_sha="${git_sha:-$(git -C "$script_dir" rev-parse HEAD 2>/dev/null || printf unknown)}"
git_branch="${git_branch:-$(git -C "$script_dir" rev-parse --abbrev-ref HEAD 2>/dev/null || printf unknown)}"
# Share the guest lock with older checkouts that still run captures.
guest_lock=/tmp/alidade-visual-qa.lock
app_cmd=/tmp/vardis-utm-app/Vardis.app/Contents/MacOS/vardis
candidate="$view-$window_size"
if [ "$dry_run" -eq 1 ]; then
    if [ "$hud_pill" = 1 ]; then
        echo "verify the HUD above the guest's fullscreen dummy window and count clicks and focus changes"
    elif [ "$multibox" = 1 ]; then
        echo "verify four IOSurface previews, resize, close and fullscreen focus with MTL_DEBUG_LAYER=1"
        echo "relaunch with MTL_DEBUG_LAYER unset for the 15 fps, <5% CPU and zero focus theft checks"
    fi
    printf 'ssh -4 -o BatchMode=yes %s: verify guest hostname, create a temporary staging directory\n' "$guest"
    if [ -n "$app_path" ]; then
        printf 'scp -4 -r %q %s:<stage>/Vardis.app\n' "$app_path" "$guest"
        app_cmd='<stage>/Vardis.app/Contents/MacOS/vardis'
    fi
    printf 'ssh -4 -o BatchMode=yes %s: acquire %s and launch %s --demo --view %s --window-size %s\n' "$guest" "$guest_lock" "$app_cmd" "$view" "$window_size"
    printf 'vardis-ax-capture windows --app Vardis --json --pid <pid>\n'
    printf 'vardis-ax-capture tree --app Vardis --bounds-out %s-bounds.json --pid <pid>\n' "$view"
    printf 'prefer axcli windows --app Vardis --json when it identifies the launched window and supplies geometry\n'
    printf 'screencapture -x -o -l <window-id> %s.png\n' "$candidate"
    printf 'scp -4 %s:<stage>/{%s.png,%s-accessibility.txt,%s-bounds.json} %q\n' "$guest" "$candidate" "$view" "$view" "$out_dir"
    printf 'write %q (dry-run example, null fields require guest measurement)\n' "$out_dir/$candidate.capture.json"
    python3 - "$view" "$window_size" "$git_sha" "$git_branch" "$guest" <<'PY'
import json
import sys

view, size, sha, branch, guest = sys.argv[1:]
print(json.dumps({
    "scope": "window", "app": "Vardis", "isolated": True, "dry_run": True,
    "view": view, "window_size": size, "host": guest, "window_id": None,
    "pixel_width": None, "pixel_height": None, "backing_scale": None,
    "git_sha": sha, "git_branch": branch, "binary_sha256": None,
}))
PY
    exit 0
fi

[[ "$git_sha" =~ ^[0-9a-f]{40}$ ]] || refuse "expected a full Git revision"
if [ -n "$app_path" ]; then
    [[ "$app_path" = /* ]] || app_path="$PWD/$app_path"
    [ -x "$app_path/Contents/MacOS/vardis" ] || refuse "app '$app_path': expected a Vardis.app bundle"
fi
helper="$script_dir/vardis-ax-capture.swift"
[ -f "$helper" ] || { echo "[UTM-SMOKE] missing Swift capture helper $helper" >&2; exit 1; }

# Recheck the target in each guest shell, including cleanup. The remote login
# shell receives only quoted args and a fixed Bash command.
# shellcheck disable=SC2016
guest_guard='
expected="$1"
caller="$2"
shift 2
actual="$(uname -n)"
if [ "$(uname -s)" != Darwin ] || [ "${actual%.local}" != "$expected" ] ||
    [ "${actual%.local}" = "${caller%.local}" ]; then
    printf "[UTM-SMOKE] refusing unexpected SSH target %s (expected %s)\\n" "$actual" "$expected" >&2
    exit 2
fi
exec /bin/bash -s -- "$@"
'
run_on_guest() {
    local command
    printf -v command '%q ' /bin/bash -c "$guest_guard" bash "$host" "$local_name" "$@"
    ssh "${transport_options[@]}" -T "$guest" "$command"
}
transport_options=(-4 -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=3)

remote_stage=""
local_stage=""
output_lock=""
cleanup() {
    if [ -n "$remote_stage" ]; then
        if ! run_on_guest "$remote_stage" <<'GUEST'
rm -rf -- "$1"
GUEST
        then
            echo "[UTM-SMOKE] could not remove guest staging directory $remote_stage" >&2
        fi
    fi
    if [ -n "$local_stage" ]; then
        rm -rf -- "$local_stage"
    fi
    if [ -n "$output_lock" ]; then
        rmdir -- "$output_lock"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

mkdir -p -- "$out_dir"
out_dir="$(cd -- "$out_dir" && pwd)"
if ! mkdir -- "$out_dir/.$view.lock"; then
    echo "[UTM-SMOKE] output directory is in use for $view: $out_dir" >&2
    exit 1
fi
output_lock="$out_dir/.$view.lock"
local_stage="$(mktemp -d "$out_dir/.capture.XXXXXX")"
# Discard old files before collection, including the alternate sidecar that
# visual-review checks first. Only validated files are ever published.
rm -f -- "$out_dir/$candidate.png" "$out_dir/$candidate.capture.json" \
    "$out_dir/$candidate.png.capture.json" "$out_dir/$view-accessibility.txt" "$out_dir/$view-bounds.json"
if [ "$hud_pill" = 1 ]; then
    rm -f -- "$out_dir/hud-layout.png" "$out_dir/hud-flight.png"
elif [ "$multibox" = 1 ]; then
    rm -f -- "$out_dir"/multibox-{validation,steady}-{strip,resized}.png
fi

stage_reply="$(run_on_guest <<'GUEST'
umask 077
mktemp -d /tmp/vardis-utm-smoke.XXXXXX
GUEST
)"
[[ "$stage_reply" =~ ^/tmp/vardis-utm-smoke\.[a-zA-Z0-9]{6}$ ]] || refuse "unexpected guest staging path"
remote_stage="$stage_reply"
scp "${transport_options[@]}" "$helper" "$guest:$remote_stage/"
if [ "$hud_pill" = 1 ] || [ "$multibox" = 1 ]; then
    scp "${transport_options[@]}" "$script_dir/vardis-hud-smoke.swift" "$guest:$remote_stage/"
fi
if [ -n "$app_path" ]; then
    scp "${transport_options[@]}" -r "$app_path" "$guest:$remote_stage/Vardis.app"
    app_cmd="$remote_stage/Vardis.app/Contents/MacOS/vardis"
fi

binary_sha256="$(run_on_guest "$remote_stage" "$guest_lock" "$app_cmd" "$view" "$window_size" "$candidate" "$git_sha" "$hud_pill" "$multibox" <<'GUEST'
set -euo pipefail
umask 077
cd -- "$1"
lock="$2"
app="$3"
view="$4"
window_size="$5"
candidate="$6"
expected_sha="$7"
hud_pill="$8"
multibox="$9"
if ! mkdir -- "$lock"; then
    echo "[UTM-SMOKE] guest lock is unavailable: $lock" >&2
    exit 1
fi
app_pid=""
stop_app() {
    if [ -n "$app_pid" ]; then
        kill "$app_pid" 2>/dev/null || true
        for attempt in 1 2 3 4 5; do
            kill -0 "$app_pid" 2>/dev/null || break
            sleep 0.2
        done
        kill -KILL "$app_pid" 2>/dev/null || true
        wait "$app_pid" 2>/dev/null || true
        app_pid=""
    fi
}
cleanup_guest() {
    stop_app
    rmdir -- "$lock"
}
trap cleanup_guest EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

if [ ! -x "$app" ]; then
    echo "[UTM-SMOKE] app is missing or is not executable: $app" >&2
    exit 1
fi
if ! LC_ALL=C grep -aFq "(git $expected_sha)" "$app"; then
    echo "[UTM-SMOKE] guest binary is unstamped or does not match $expected_sha" >&2
    exit 2
fi
digest="$(shasum -a 256 "$app")"
# Scope the debug layer to the validation process only. Both passes use
# the same signed executable, tracing filters, guest lock and demo fixtures.
unset MTL_DEBUG_LAYER
launch_app() {
    local mode="$1"
    if [ "$mode" = validation ]; then
        MTL_DEBUG_LAYER=1 RUST_LOG=info,mimir=debug,vardis=debug "$app" \
            --demo --view "$view" --window-size "$window_size" >app.log 2>&1 </dev/null &
    else
        RUST_LOG=info,mimir=debug,vardis=debug "$app" \
            --demo --view "$view" --window-size "$window_size" >app.log 2>&1 </dev/null &
    fi
    app_pid=$!
}

measure_window() {
    local output="$1" id owner field kind value
    local measures=()
    if [ "$window_source" = axcli ]; then
        axcli windows --app Vardis --json >"$output" || return 1
    else
        "$tool" windows --app Vardis --json --pid "$app_pid" >"$output" || return 1
    fi
    id="$(plutil -extract wid raw -expect integer -o - "$output")" || return 1
    owner="$(plutil -extract pid raw -expect integer -o - "$output")" || return 1
    [[ "$id" =~ ^[1-9][0-9]*$ && "$owner" = "$app_pid" ]] || return 1
    for field in width height backing_scale; do
        kind="$(plutil -type "$field" "$output")" || return 1
        [[ "$kind" = integer || "$kind" = float ]] || return 1
        value="$(plutil -extract "$field" raw -o - "$output")" || return 1
        # plutil prints equal integer and floating-point values differently.
        value="$(awk -v number="$value" 'BEGIN {if (number <= 0) exit 1; printf "%.12g", number}')" || return 1
        measures+=("$value")
    done
    printf '%s %s %s %s %s\n' "$id" "$owner" "${measures[@]}"
}

source_sha="$(shasum -a 256 vardis-ax-capture.swift)"
tool_dir="$HOME/Library/Caches/vardis-visual-qa/${source_sha%% *}"
mkdir -p -- "$tool_dir"
tool="$tool_dir/vardis-ax-capture"
if [ ! -x "$tool" ]; then
    xcrun swiftc vardis-ax-capture.swift -o vardis-ax-capture
    mv -f -- vardis-ax-capture "$tool"
fi
capture_window() {
    window_source=axcli
    measurement=""
    if command -v axcli >/dev/null; then
        for attempt in 1 2 3; do
            kill -0 "$app_pid" 2>/dev/null || break
            if measurement="$(measure_window window.json 2>/dev/null)"; then
                break
            fi
            # A text-only window ID can be used once Swift measures its geometry.
            if [[ "$(axcli windows --app Vardis 2>/dev/null)" =~ ^[1-9][0-9]*$ ]]; then
                # The window may have opened between the structured and text queries.
                measurement="$(measure_window window.json 2>/dev/null)" || true
                break
            fi
            sleep 1
        done
    fi
    if [ -z "$measurement" ]; then
        window_source=native
        for attempt in {1..15}; do
            kill -0 "$app_pid" 2>/dev/null || break
            if measurement="$(measure_window window.json 2>window-error.log)"; then
                break
            fi
            sleep 1
        done
        if [ -z "$measurement" ]; then
            if [ -s window-error.log ]; then
                cat window-error.log >&2
            fi
            echo "[UTM-SMOKE] Vardis did not open a capturable window" >&2
            exit 1
        fi
    fi

    # Wait for the first rendered frames before measuring and collecting.
    sleep 1
    measurement="$(measure_window window.json)" ||
        { echo "[UTM-SMOKE] refusing window without verified app ownership" >&2; exit 2; }
    wid="${measurement%% *}"

    # Collect labels and bounds from the same settled, process-specific tree.
    "$tool" tree --app Vardis --pid "$app_pid" --bounds-out "$view-bounds.json" >"$view-accessibility.txt"
    test -s "$view-accessibility.txt"
    test -s "$view-bounds.json"
    verify_window() {
        local current
        current="$(measure_window window-after.json)" && [ "$current" = "$measurement" ] ||
            { echo "[UTM-SMOKE] Vardis window changed during capture" >&2; exit 1; }
    }
    verify_window
    /usr/sbin/screencapture -x -o -l "$wid" "$candidate.png"
    verify_window
}

if [ "$multibox" = 1 ]; then
    passes=(validation steady)
elif [ "$hud_pill" = 1 ]; then
    passes=(hud)
else
    passes=(window)
fi
if [ "${passes[0]}" != window ]; then
    xcrun swiftc vardis-hud-smoke.swift -o vardis-hud-smoke
fi
for mode in "${passes[@]}"; do
    launch_app "$mode"
    capture_window
    if [ "$mode" = validation ]; then
        grep -i 'Metal API Validation Enabled' app.log >&2 ||
            { echo "Missing Metal validation startup confirmation" >&2; exit 1; }
    elif [ "$mode" = steady ] && grep -qi 'Metal API Validation Enabled' app.log; then
        echo "Cannot measure steady state with validation enabled" >&2
        exit 1
    fi
    if [ "$mode" != window ] && ! ./vardis-hud-smoke "$app_pid" "$mode" >&2; then
        grep -Ei 'HUD panel|multibox|Metal API|validation|panicked|assertion|error' app.log | tail -20 >&2 || true
        exit 1
    fi
    if [ "$multibox" = 1 ]; then
        kill -0 "$app_pid"
        stop_app
        if grep -Ei 'validation error|failed assertion|Metal API Validation.*(failed|error)|panicked|MTLDebug.*error' app.log >&2; then
            exit 1
        fi
        echo "[UTM-SMOKE] $mode complete, no Metal validation errors" >&2
    fi
done
printf '%s' "${digest%% *}"
GUEST
)"

[[ "$binary_sha256" =~ ^[0-9a-f]{64}$ ]] || refuse "invalid guest binary digest"
files=("$candidate.png" "$view-accessibility.txt" "$view-bounds.json" window.json)
if [ "$hud_pill" = 1 ]; then
    files+=(hud-layout.png hud-flight.png)
elif [ "$multibox" = 1 ]; then
    files+=(multibox-{validation,steady}-{strip,resized}.png)
fi
sources=()
for file in "${files[@]}"; do
    sources+=("$guest:$remote_stage/$file")
done
scp "${transport_options[@]}" "${sources[@]}" "$local_stage/"

python3 - "$local_stage" "$view" "$window_size" "$git_sha" "$git_branch" "$guest" "$binary_sha256" <<'PY'
import json
import math
from pathlib import Path
import struct
import sys

stage, view, size, sha, branch, guest, digest = sys.argv[1:]
stage = Path(stage)
candidate = f"{view}-{size}"
width, height = map(int, size.split("x"))
try:
    window = json.loads((stage / "window.json").read_text())
    window_id = window["wid"]
    if type(window_id) is not int or window_id <= 0:
        raise ValueError(f"invalid window ID {window_id!r}")
    scale = window["backing_scale"]
    if isinstance(scale, bool) or not math.isfinite(scale) or scale <= 0:
        raise ValueError(f"invalid backing scale {scale!r}")
    measured = (window["width"], window["height"])
    if measured != (width, height):
        raise ValueError(f"measured logical size {measured}, requested {size}")
    expected = (width * scale, height * scale)
    with (stage / f"{candidate}.png").open("rb") as capture:
        header = capture.read(24)
    if header[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" or len(header) != 24:
        raise ValueError("capture lacks a PNG header")
    pixels = struct.unpack(">II", header[16:])
    if pixels != expected:
        raise ValueError(f"captured pixels {pixels}, expected {expected} at backing scale {scale}")
    tree = (stage / f"{view}-accessibility.txt").read_text()
    bounds = json.loads((stage / f"{view}-bounds.json").read_text())
    viewport = bounds["viewport"]
    if (viewport["width"], viewport["height"]) != measured:
        raise ValueError("accessibility bounds do not match the captured window")
    elements = bounds["elements"]
    if not isinstance(elements, list) or len(elements) <= 15 or not any(
        element["role"] in {"button", "statictext", "textinput", "checkbox", "tab"}
        and element["id"].strip() and f': {element["id"]}\n' in tree for element in elements
    ):
        raise ValueError("expected >15 bounded app elements and matching widget labels")
except (KeyError, OSError, TypeError, ValueError) as exc:
    sys.exit(f"[UTM-SMOKE] invalid capture: {exc}")

sidecar = {
    "scope": "window", "app": "Vardis", "isolated": True,
    "view": view, "window_size": size, "host": guest, "window_id": window_id,
    "pixel_width": pixels[0], "pixel_height": pixels[1], "backing_scale": scale,
    "git_sha": sha, "git_branch": branch, "binary_sha256": digest,
}
(stage / f"{candidate}.capture.json").write_text(json.dumps(sidecar, indent=2) + "\n")
PY

mv -f -- "$local_stage/$view-bounds.json" "$out_dir/"
if [ "$hud_pill" = 1 ]; then
    mv -f -- "$local_stage/hud-layout.png" "$local_stage/hud-flight.png" "$out_dir/"
elif [ "$multibox" = 1 ]; then
    mv -f -- "$local_stage"/multibox-{validation,steady}-{strip,resized}.png "$out_dir/"
fi
mv -f -- "$local_stage/$view-accessibility.txt" "$local_stage/$candidate.png" "$out_dir/"
mv -f -- "$local_stage/$candidate.capture.json" "$out_dir/"
echo "[UTM-SMOKE] captured $out_dir/$candidate.png from $guest"
