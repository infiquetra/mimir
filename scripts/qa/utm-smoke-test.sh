#!/usr/bin/env bash
# Exercise Tier 2 contracts with local fixtures and stubbed transport.
set -euo pipefail
cd "$(dirname "$0")/../.."
unset VARDIS_UTM_HOST ALIDADE_UTM_HOST UTM_HOST

fixture="$(mktemp -d)"
trap 'rm -rf -- "$fixture"' EXIT
mkdir "$fixture/bin" "$fixture/qa"
cp scripts/qa/utm-smoke.sh "$fixture/qa/"
cp scripts/qa/vardis-ax-capture.swift "$fixture/qa/"
smoke="$fixture/qa/utm-smoke.sh"
export UTM_MOCK_LOG="$fixture/transport.log"
export PATH="$fixture/bin:$PATH"
export ALIDADE_HEIMDALL_LOCK_PATH="$fixture/heimdall.lock"
UTM_MOCK_SHA="$(git rev-parse HEAD)"
UTM_MOCK_DIGEST="$(printf 'a%.0s' {1..64})"
export UTM_MOCK_SHA UTM_MOCK_DIGEST

cat >"$fixture/bin/ssh" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
echo ssh >>"$UTM_MOCK_LOG"
if [ "${UTM_MOCK_WRONG_HOST:-0}" -eq 1 ]; then
    uname() { [ "$1" = -n ] && echo some-other-mac || echo Darwin; }
    export -f uname
    exec bash -c "${!#}"
fi
case "$(cat)" in
    *'mktemp -d'*) printf '/tmp/vardis-utm-smoke.Abc123\n' ;;
    *screencapture*) printf '%s' "$UTM_MOCK_DIGEST" ;;
    *'rm -rf'*) echo cleanup >>"$UTM_MOCK_LOG" ;;
    *) exit 1 ;;
esac
MOCK
cat >"$fixture/bin/scp" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
echo scp >>"$UTM_MOCK_LOG"
case "${!#}" in
    macos-test-03.local:/tmp/vardis-utm-smoke.Abc123/*) exit 0 ;;
esac
python3 - "$@" <<'PY'
import json
import os
from pathlib import Path
import struct
import sys

dest = Path(sys.argv[-1])
for src in (arg for arg in sys.argv[1:-1] if arg.startswith("macos-test-03.local:")):
    target = dest / src.rsplit("/", 1)[1]
    if target.suffix == ".png":
        width = 1440 if os.environ.get("UTM_MOCK_BAD_PIXELS") else 2880
        target.write_bytes(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" + struct.pack(">II", width, 1800))
    elif target.suffix == ".txt":
        target.write_text("AXWindow: Vardis\n  AXButton: Dashboard\n")
    elif target.name == "window.json":
        target.write_text(json.dumps(dict(wid=12, pid=34, width=1440, height=900, backing_scale=2)))
    elif target.name.endswith("-bounds.json"):
        if os.environ.get("UTM_MOCK_NO_BOUNDS"):
            continue
        count = int(os.environ.get("UTM_MOCK_COUNT", "16"))
        label = os.environ.get("UTM_MOCK_LABEL", "Dashboard")
        elements = [dict(id=label, role="button", bounds=dict(x=i, y=5, width=20, height=10))
                    for i in range(count)]
        target.write_text(json.dumps(dict(viewport=dict(width=1440, height=900), elements=elements)))
    else:
        sys.exit(f"unexpected mock transfer: {src}")
PY
MOCK
chmod +x "$fixture/bin/ssh" "$fixture/bin/scp"

fail() { echo "FAIL: $*" >&2; exit 1; }
expect_exit() {
    local expected="$1" code=0
    shift
    "$@" >"$fixture/last-run.log" 2>&1 || code=$?
    if [ "$code" -ne "$expected" ]; then
        cat "$fixture/last-run.log" >&2
        fail "$* exited $code, want $expected"
    fi
}

out="$("$smoke" --dry-run --out-dir "$fixture/no-output")"
for fragment in macos-test-03.local Vardis.app/Contents/MacOS/vardis vardis-ax-capture \
    /tmp/alidade-visual-qa.lock \
    '--window-size 1440x900' 'screencapture -x -o -l' \
    dashboard-1440x900.capture.json dashboard-accessibility.txt dashboard-bounds.json \
    'axcli windows --app Vardis --json' 'vardis-ax-capture tree --app Vardis'; do
    [[ "$out" == *"$fragment"* ]] || fail "dry-run is missing $fragment"
done
python3 - "$out" <<'PY'
import json
import sys

data = json.loads(sys.argv[1].splitlines()[-1])
assert data["dry_run"] and data["isolated"] and data["window_size"] == "1440x900", data
assert data["app"] == "Vardis", data
assert all(data[key] is None for key in ("window_id", "pixel_width", "pixel_height", "backing_scale")), data
assert data["git_sha"] and data["git_branch"], data
PY
[ ! -e "$fixture/no-output" ] || fail "dry-run created an output directory"

for view in starmap star-map map combat-aar aar combat intel; do
    out="$("$smoke" --dry-run --view "$view" --window-size=1280X800)"
    [[ "$out" == *"--view $view --window-size 1280x800"* && "$out" == *"$view-1280x800.png"* ]] ||
        fail "dry-run lost the requested view or window size: $view"
done

expect_exit 2 env UTM_HOST=localhost "$smoke" --dry-run
expect_exit 2 env ALIDADE_UTM_HOST=127.0.0.1 "$smoke" --dry-run
expect_exit 2 env VARDIS_UTM_HOST=127.0.0.1 "$smoke" --dry-run
expect_exit 0 env VARDIS_UTM_HOST=macos-test-03 ALIDADE_UTM_HOST=localhost "$smoke" --dry-run
for target in localhost 127.0.0.1 127.1.2.3 ::1 "$(uname -n)" some-other-mac macos-test-03.local; do
    expect_exit 2 "$smoke" --host "$target" --dry-run
done
expect_exit 2 "$smoke" --view 'x; id' --dry-run
expect_exit 2 "$smoke" --hud-pill --host macos-test-02 --dry-run
expect_exit 0 "$smoke" --hud-pill --host macos-test-03 --dry-run
grep -q 'fullscreen dummy window' "$fixture/last-run.log" || fail "missing HUD check"
expect_exit 2 "$smoke" --hud-pill --multibox-strip --host macos-test-03 --dry-run
expect_exit 0 "$smoke" --multibox-strip --host macos-test-03 --dry-run
grep -q 'four IOSurface previews' "$fixture/last-run.log" || fail "missing multibox check"
grep -q 'MTL_DEBUG_LAYER=1' "$fixture/last-run.log" || fail "missing Metal validation pass"
grep -q 'MTL_DEBUG_LAYER unset' "$fixture/last-run.log" || fail "missing separate CPU pass"
for size in abc 1440x x900 100x100 3841x900 1440x2161 '1440x900; id' 99999x99999; do
    expect_exit 2 "$smoke" --window-size "$size" --dry-run
done
expect_exit 2 "$smoke" --window-size --dry-run

# Run both cases in one Python process so the exclusive fixture lock is held
# for the entire child invocation without relying on flock(1).
python3 - "$smoke" <<'PY'
import fcntl
import os
import subprocess
import sys

with open(os.environ["ALIDADE_HEIMDALL_LOCK_PATH"], "wb") as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    command = [sys.argv[1], "--host", "macos-test-02", "--dry-run"]
    held = subprocess.run(command, capture_output=True, text=True)
    if held.returncode != 1 or "Heimdall's guest lock is held" not in held.stderr:
        sys.exit(f"FAIL: held lock returned {held.returncode}: {held.stderr}")
    fcntl.flock(lock, fcntl.LOCK_UN)
    free = subprocess.run(command, capture_output=True, text=True)
    if free.returncode != 0 or "macos-test-02.local" not in free.stdout:
        sys.exit(f"FAIL: free lock returned {free.returncode}: {free.stderr}")
PY
[ ! -e "$UTM_MOCK_LOG" ] || fail "a local guard or dry-run invoked transport"

output="$fixture/out"
expect_exit 2 env UTM_MOCK_WRONG_HOST=1 "$smoke" --out-dir "$output" --git-sha "$UTM_MOCK_SHA"
[ "$(cat "$UTM_MOCK_LOG")" = ssh ] || fail "unexpected remote hostname allowed staging or copying"

app="$fixture/custom bundle.app"
mkdir -p "$app/Contents/MacOS"
touch "$app/Contents/MacOS/vardis"
chmod +x "$app/Contents/MacOS/vardis"
capture=("$smoke" --out-dir "$output" --git-sha "$UTM_MOCK_SHA" --git-branch manual-branch --app "$app")
expect_exit 0 "${capture[@]}"
png="$output/dashboard-1440x900.png"
sidecar="$output/dashboard-1440x900.capture.json"
tree="$output/dashboard-accessibility.txt"
bounds="$output/dashboard-bounds.json"
if [[ ! -s "$png" || ! -s "$tree" || ! -s "$bounds" ]]; then
    fail "capture missing required files"
fi
python3 - "$sidecar" <<'PY'
import json
import os
from pathlib import Path
import sys

data = json.loads(Path(sys.argv[1]).read_text())
expected = dict(scope="window", app="Vardis", isolated=True, window_id=12, pixel_width=2880,
                pixel_height=1800, backing_scale=2, git_sha=os.environ["UTM_MOCK_SHA"],
                binary_sha256=os.environ["UTM_MOCK_DIGEST"], git_branch="manual-branch")
assert {key: data[key] for key in expected} == expected, data
PY

touch "$png.capture.json"
expect_exit 1 env UTM_MOCK_NO_BOUNDS=1 "${capture[@]}"
if [[ -e "$bounds" || -e "$png.capture.json" ]]; then
    fail "rerun retained stale bounds or sidecar"
fi

expect_exit 1 env UTM_MOCK_COUNT=3 "${capture[@]}"
expect_exit 1 env UTM_MOCK_COUNT=15 "${capture[@]}"
expect_exit 1 env UTM_MOCK_LABEL=Unrelated "${capture[@]}"
expect_exit 2 env UTM_MOCK_DIGEST=invalid "${capture[@]}"
expect_exit 1 env UTM_MOCK_BAD_PIXELS=1 "${capture[@]}"
for path in "$png" "$sidecar" "$tree" "$bounds" "$output/.dashboard.lock"; do
    [ ! -e "$path" ] || fail "failed capture retained $path"
done
cleanup_count="$(grep -c '^cleanup$' "$UTM_MOCK_LOG")"
[ "$cleanup_count" -eq 7 ] ||
    fail "capture paths omitted guest staging cleanup"

# Exercise the real suite with mocked transport. No provider or browser may
# run before stale binaries, changed digests and duplicate views are rejected.
mkdir -p "$fixture/scripts/qa"
cp scripts/qa/{utm-smoke.sh,visual-review-suite.sh,vardis-ax-capture.swift} "$fixture/scripts/qa/"
suite="$fixture/scripts/qa/visual-review-suite.sh"
export CLAUDE_PLUGIN_ROOT="$fixture"
touch "$fixture/scripts/visual_review.py"
cat >"$fixture/bin/git" <<'MOCK'
#!/usr/bin/env bash
case "${!#}" in
    --git-common-dir) echo "$CLAUDE_PLUGIN_ROOT/.git" ;;
    HEAD) echo "$UTM_MOCK_SHA" ;;
    *) exit 1 ;;
esac
MOCK
chmod +x "$fixture/bin/git"
binary="$app/Contents/MacOS/vardis"
printf 'Vardis 0.1.0 (git %040d)\n' 0 >"$binary"
: >"$UTM_MOCK_LOG"
expect_exit 2 "$suite" --app "$app"
grep -q 'unstamped or stale' "$fixture/last-run.log" || fail "missed stale build"
[ ! -s "$UTM_MOCK_LOG" ] || fail "stale binary reached transport"
printf 'Vardis 0.1.0 (git %s)\n' "$UTM_MOCK_SHA" >"$binary"
expect_exit 2 "$suite" --app "$app" --view skills
grep -q 'Invalid binary or revision' "$fixture/last-run.log" || fail "missed changed binary"
digest="$(shasum -a 256 "$binary")"
export UTM_MOCK_DIGEST="${digest%% *}"
expect_exit 0 "$suite" --app "$app" --view skills
expect_exit 2 "$suite" --app "$app"
grep -q 'Identical captures for dashboard and characters' "$fixture/last-run.log" ||
    fail "missed duplicate captures"

echo "utm-smoke-test: ok"
