#!/usr/bin/env bash
# Local ad-hoc builds only. The host builds the observer and transfers artifacts.
# No checkout, package manager, compiler, or profile is sent to the guest.
set -euo pipefail
[[ $# = 4 ]] || { echo "usage: $0 BUILD_DIR PREVIOUS_DMG PREVIOUS_SHA256 OUTPUT_DIR" >&2; exit 2; }
out=$1
old=$2
old_sha=$3
proof=$4
here=$(cd "$(dirname "$0")" && pwd)
tag=$(plutil -extract tag raw -o - "$out/provenance.json")
"$here/../release-macos.sh" check "$tag" "$out"
image="$out/Vardis-${tag#vardis-v}-arm64.dmg"
sha=$(shasum -a 256 < "$image" | awk '{print $1}')
[[ "$old_sha" =~ ^[0-9a-f]{64}$ && "$old_sha" != "$sha" &&
   "$(shasum -a 256 < "$old" | awk '{print $1}')" = "$old_sha" ]]
mkdir -p "$proof"
xcrun swiftc -target arm64-apple-macos13.0 "$here/vardis-ax-capture.swift" -o "$proof/observer"
guest=macos-test-03.local
opts=(-4 -o BatchMode=yes -o ConnectTimeout=10)
remote() { ssh "${opts[@]}" -T "$guest" "$@"; }
# shellcheck disable=SC2016 # Identity and staging are checked by the remote shell.
stage=$(remote 'test "$(uname -s)" = Darwin && test "$(scutil --get LocalHostName)" = macos-test-03 && mktemp -d /private/tmp/vardis-699.XXXXXX')
[[ "$stage" =~ ^/private/tmp/vardis-699\.[a-zA-Z0-9]{6}$ ]]
cleanup() {
    scp "${opts[@]}" -r "$guest:$stage/evidence" "$proof/" || echo "no guest evidence" >&2
    remote "test \"\$(scutil --get LocalHostName)\" = macos-test-03 && ! test -e /tmp/alidade-visual-qa.lock && rm -rf -- '$stage'"
}
trap cleanup EXIT
scp "${opts[@]}" "$proof/observer" "$guest:$stage/"
scp "${opts[@]}" "$image" "$guest:$stage/current.dmg"
scp "${opts[@]}" "$old" "$guest:$stage/previous.dmg"
remote "/bin/bash -s -- $stage $sha $old_sha" <<'GUEST'
set -euo pipefail
umask 077
[[ "$(uname -s)" = Darwin && "$(scutil --get LocalHostName)" = macos-test-03 ]]
cd "$1"
lock=/tmp/alidade-visual-qa.lock
mkdir "$lock" || { echo 'visual QA guest busy' >&2; exit 1; }
pid=
mounted=
nonadmin=
stop_app() {
    if [[ -n "$pid" ]]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" || true
        pid=
    fi
}
cleanup_guest() {
    stop_app
    if [[ -n "$mounted" ]]; then hdiutil detach "$mounted"; fi
    if [[ -n "$nonadmin" ]]; then sudo -n -u nobody rm -rf -- "$nonadmin"; fi
    rmdir "$lock"
}
trap cleanup_guest EXIT
trap 'exit 1' HUP INT TERM
mkdir evidence
sw_vers
digest() { shasum -a 256 < "$1" | awk '{print $1}'; }
[[ "$(digest current.dmg)" = "$2" && "$(digest previous.dmg)" = "$3" ]]
echo "verified both images"
cp current.dmg corrupt.dmg
printf 'corrupt' >> corrupt.dmg
[[ "$(digest corrupt.dmg)" != "$2" ]]
echo "corrupt image rejected before mount"
root=$PWD
install="$root/Pilot Name/Applications"
app="$install/Vardis.app"
binary="$app/Contents/MacOS/vardis"
mkdir -p "$install"
unpack() {
    local version=$1
    local disk="$root/disk"
    mkdir -p "$disk"
    chmod 755 "$disk"
    hdiutil attach -quiet -readonly -verify -nobrowse -noautoopen -mountpoint "$disk" "$version.dmg"
    mounted=$disk
    codesign --verify --deep --strict "$disk/Vardis.app"
    # This fixture models local builds only. Never approve a rejected download.
    codesign -dv "$disk/Vardis.app" 2>&1 | grep -Fx 'Signature=adhoc'
    ditto "$disk/Vardis.app" "$install/$version.app"
    codesign --verify --deep --strict "$install/$version.app"
    if [[ "$version" = current ]]; then
        # Drop privileges for a second install in a standard user's own directory.
        nonadmin=$(sudo -n -u nobody mktemp -d /private/tmp/vardis-std.XXXXXX)
        [[ "$nonadmin" =~ ^/private/tmp/vardis-std\.[a-zA-Z0-9]{6}$ ]]
        chmod 755 "$root"
        sudo -n -u nobody /bin/bash -s -- "$disk" "$nonadmin" <<'STANDARD'
set -euo pipefail
[[ "$(id -u)" != 0 && " $(id -Gn) " != *" admin "* ]] || exit 1
target="$2/Local Applications/Vardis.app"
ditto "$1/Vardis.app" "$target"
codesign --verify --deep --strict "$target"
echo "non-administrator install and signature verified"
STANDARD
        chmod 700 "$root"
    fi
    hdiutil detach -quiet "$disk"
    mounted=
}
unpack previous
unpack current
mv "$install/previous.app" "$app"
previous=$(digest "$binary")
mv "$app" "$install/Rollback.app"
mv "$install/current.app" "$app"
codesign --verify --deep --strict "$app"
current=$(digest "$binary")
[[ "$previous" != "$current" ]]
echo "upgraded $previous to $current"
assessment=0
spctl --assess --verbose=4 --type execute "$app" >evidence/gatekeeper.txt 2>&1 || assessment=$?
cat evidence/gatekeeper.txt
echo "Gatekeeper assessment exit $assessment"
if [[ $assessment != 0 ]]; then grep -q 'rejected' evidence/gatekeeper.txt; fi

# Normal local developer execution only. No trust settings or quarantine
# attributes are changed. Restrict the process further for the offline test.
profile="(version 1)(allow default)(deny network*)(deny file-read* (subpath \"$HOME/.cargo\")(subpath \"$HOME/.rustup\")(subpath \"$HOME/workspace\"))"
pilot="$root/First Launch"
launch() {
    local name=$1
    shift
    mkdir -p "$pilot/tmp"
    /usr/bin/env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$pilot" TMPDIR="$pilot/tmp" \
        VARDIS_DISABLE_TRAY=1 RUST_LOG=info /usr/bin/sandbox-exec -p "$profile" \
        "$binary" --window-size 1440x900 "$@" > "$name.log" 2>&1 </dev/null &
    pid=$!
    for _ in {1..30}; do
        kill -0 "$pid" || { echo "launch failed: $name" >&2; exit 1; }
        if ./observer windows --app Vardis --pid "$pid" --json > window.json 2>/dev/null; then
            return
        fi
        sleep 0.5
    done
    echo "no window: $name" >&2
    exit 1
}
observe() {
    local name=$1 window
    shift
    ./observer tree --app Vardis --pid "$pid" --bounds-out "evidence/$name.json" > "evidence/$name.txt"
    for label in "$@"; do grep -Fq "$label" "evidence/$name.txt" || { echo "missing $label" >&2; exit 1; }; done
    window=$(./observer windows --app Vardis --pid "$pid")
    [[ "$window" =~ ^[1-9][0-9]*$ ]]
    /usr/sbin/screencapture -x -o -l "$window" "evidence/$name.png"
    [[ "$(./observer windows --app Vardis --pid "$pid")" = "$window" ]]
    echo "$name verified ($*)"
}
press() {
    ./observer tree --app Vardis --pid "$pid" --press "$1" >/dev/null
}
launch welcome
observe welcome 'Try offline demo' 'No sign-in or game client needed.'
if grep -Eq 'startup sync queued|CAMPAIGNS.*fetch started' welcome.log; then
    echo 'background network work at onboarding' >&2
    exit 1
fi
press 'Try offline demo'
observe first-fit 'Close-range Rifter' 'Fit actions'
stop_app

pilot="$root/Returning Pilot"
support="$pilot/Library/Application Support"
legacy="$support/com.infiquetra.mimir/mimir.db"
live="$support/com.infiquetra.vardis/vardis.db"
mkdir -p "$(dirname "$legacy")"
sqlite3 "$legacy" <<'SQL'
PRAGMA user_version=2;
CREATE TABLE characters(character_id INTEGER PRIMARY KEY,name TEXT NOT NULL,corporation_id INTEGER NOT NULL,alliance_id INTEGER,is_active INTEGER NOT NULL,updated_at TEXT NOT NULL);
CREATE TABLE skill_plans(plan_id INTEGER PRIMARY KEY,character_id INTEGER NOT NULL,name TEXT NOT NULL,description TEXT NOT NULL,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
CREATE TABLE skill_plan_entries(character_id INTEGER,plan_id INTEGER,sort_position INTEGER,skill_id INTEGER,target_level INTEGER,PRIMARY KEY(character_id,plan_id,sort_position));
INSERT INTO characters VALUES(1,'Ada',11,12,1,'2026-11-15T00:00:00Z');
INSERT INTO skill_plans VALUES(10,1,'Scout','Route planning','2026-11-13T00:00:00Z','2026-11-14T00:00:00Z');
INSERT INTO skill_plan_entries VALUES(1,10,0,3436,3),(1,10,1,3300,4);
SQL
records() {
    sqlite3 -readonly "$1" 'SELECT * FROM characters; SELECT * FROM skill_plans; SELECT * FROM skill_plan_entries ORDER BY sort_position;'
}
before=$(records "$legacy")
legacy_hash=$(digest "$legacy")
launch migration
observe migration 'Ada'
stop_app
[[ -f "$live" && "$(records "$live")" = "$before" && "$(digest "$legacy")" = "$legacy_hash" ]]
sqlite3 "$live" "UPDATE skill_plans SET name='Scout II';"
updated=$(records "$live")
[[ "$before" != "$updated" ]]
launch existing
observe existing 'Ada'
stop_app
[[ "$(records "$live")" = "$updated" ]]
echo "legacy and existing profiles preserved"
sqlite3 "$live" 'PRAGMA wal_checkpoint(TRUNCATE);' >/dev/null
live_hash=$(digest "$live")
profile="$profile(deny file-read* file-write* (subpath \"$support\"))"
if /usr/bin/sandbox-exec -p "$profile" /bin/cat "$live" >/dev/null 2>&1; then
    echo "offline sandbox allowed live database access" >&2
    exit 1
fi
launch fitting --demo --view fittings
observe fittings 'Close-range Rifter' 'Fit actions'
grep -q 'skipping live storage and network clients' fitting.log
press 'Choose saved fitting: Close-range Rifter'
press 'Mission Runner · Rifter'
press 'Fit actions'
press 'Plan in Pantry'
press 'Choose station'
press 'Jita IV - Moon 4 - Caldari Navy Assembly Plant'
observe result '0 of 1 ready here' 'Isogen' '10 missing'
stop_app
launch pantry --demo --view pantry
observe pantry 'Pantry' 'Fit readiness' 'Offline'
stop_app
[[ "$(digest "$live")" = "$live_hash" && "$(digest "$legacy")" = "$legacy_hash" ]]
echo "offline demo left databases unchanged $live_hash $legacy_hash"
mv "$app" "$install/Upgrade.app"
mv "$install/Rollback.app" "$app"
codesign --verify --deep --strict "$app"
[[ "$(digest "$binary")" = "$previous" ]]
rm -rf -- "$app" "$install/Upgrade.app"
[[ ! -e "$app" && "$(records "$live")" = "$updated" ]]
echo "rollback and uninstall preserved the profile"
GUEST
