#!/usr/bin/env bash
# A local build is always ad hoc. Only the separately approved workflow signs
# an app with Developer ID and submits a disk image for notarization.
set -euo pipefail
umask 077
fail() { echo "[release] $*" >&2; exit 1; }
usage() {
    fail "usage: $0 validate-tag TAG | {build|image|finalize|check} TAG DIR | verify-download TAG DMG TRUSTED_SHA256 [EXPIRY_UNIX]"
}

digest() {
    shasum -a 256 < "$1" | awk '{print $1}'
}

[[ $# -ge 2 ]] || usage
command=$1
tag=$2
[[ "$tag" =~ ^vardis-v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] ||
    fail "expected an application tag vardis-vX.Y.Z"
version=${tag#vardis-v}
name="Vardis-$version-arm64.dmg"

# This subcommand is portable and requires neither a checkout nor a mount.
# The caller pins a digest from trusted release metadata, never from the file.
if [[ "$command" = verify-download ]]; then
    [[ $# = 4 || $# = 5 ]] || usage
    [[ "${3##*/}" = "$name" && -f "$3" && ! -L "$3" && -s "$3" ]] || fail "missing or stale disk image"
    if [[ $# = 5 ]]; then
        [[ "$5" =~ ^[1-9][0-9]{0,10}$ && "$5" -gt "$(date +%s)" ]] || fail "download expired"
    fi
    [[ "$4" =~ ^[0-9a-f]{64}$ && "$(digest "$3")" = "$4" ]] || fail "download checksum mismatch"
    echo "[release] verified $name"
    exit 0
fi

root=$(cd "$(dirname "$0")/.." && pwd)
package=$(awk -F'"' '/^\[package\]/{pkg=1;next} /^\[/{pkg=0} pkg && /^version *=/{print $2;exit}' "$root/Cargo.toml")
[[ "$version" = "$package" ]] || fail "tag differs from Cargo.toml"
if [[ "$command" = validate-tag ]]; then
    [[ $# = 2 ]] || usage
    exit 0
fi
[[ $# = 3 && -n "$3" ]] || usage
case "$command" in build|image|finalize|check) ;; *) usage ;; esac
[[ "$(uname -s)" = Darwin && "$(uname -m)" = arm64 ]] || fail "requires Apple silicon macOS"
revision=$(git -C "$root" rev-parse --verify HEAD)
[[ "$revision" =~ ^[0-9a-f]{40}$ ]] || fail "invalid git revision"
if [[ "$command" = build ]]; then
    mkdir -p -- "$3"
    [[ -z "$(ls -A "$3")" ]] || fail "use an empty output directory"
    git -C "$root" diff --quiet HEAD -- || fail "commit tracked changes before building"
fi
out=$(cd -- "$3" && pwd -P)
image="$out/$name"
work=$(mktemp -d)
mount="$work/disk"
mounted=false
cleanup() {
    if "$mounted"; then
        hdiutil detach -quiet "$mount" || { echo "unable to detach $mount" >&2; exit 1; }
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT

verify_app() {
    local app=$1 plist="$1/Contents/Info.plist" bin="$1/Contents/MacOS/vardis"
    [[ -d "$app" && ! -L "$app" && -x "$bin" && ! -L "$bin" ]] || fail "missing application"
    codesign --verify --deep --strict "$app" || fail "invalid application signature"
    [[ "$(plutil -extract CFBundleIdentifier raw "$plist")" = com.infiquetra.vardis &&
       "$(plutil -extract CFBundleExecutable raw "$plist")" = vardis &&
       "$(plutil -extract CFBundleShortVersionString raw "$plist")" = "$version" &&
       "$(lipo -archs "$bin")" = arm64 ]] || fail "wrong application identity, version or architecture"
    LC_ALL=C grep -aFq "Vardis $version (git $revision)" "$bin" || fail "stale binary"
}

if [[ "$command" = build ]]; then
    # The disk image can be installed for other local users.
    (umask 022; bash "$root/scripts/bundle-macos.sh" --sign - --no-install --out-dir "$out")
fi
if [[ "$command" = build || "$command" = image ]]; then
    verify_app "$out/Vardis.app"
    [[ ! -e "$image" && ! -L "$image" ]] || fail "disk image already exists"
    # hdiutil inherits the root permissions of the source folder. It must be
    # traversable even when a different user mounts the image.
    mkdir -m 755 "$work/payload"
    ditto "$out/Vardis.app" "$work/payload/Vardis.app"
    hdiutil create -quiet -volname Vardis -srcfolder "$work/payload" -format UDZO -fs HFS+ "$image"
    if [[ "$command" = image ]]; then exit 0; fi
fi

# Compute all release metadata from the final (possibly stapled) bytes.
[[ -f "$image" && ! -L "$image" && -s "$image" ]] || fail "disk image missing"
sha=$(digest "$image")
if [[ "$command" = check ]]; then
    [[ "$(head -n 1 "$out/SHA256SUMS")" = "$sha  $name" ]] || fail "disk image checksum mismatch"
fi
mkdir "$mount"
hdiutil attach -quiet -readonly -nobrowse -noautoopen -verify -mountpoint "$mount" "$image"
mounted=true
verify_app "$mount/Vardis.app"
binary_sha=$(digest "$mount/Vardis.app/Contents/MacOS/vardis")
cat > "$work/vardis.rb" <<EOF
cask "vardis" do
  version "$version"
  sha256 "$sha"

  url "https://github.com/infiquetra/mimir/releases/download/vardis-v#{version}/Vardis-#{version}-arm64.dmg"
  name "Vardis"
  desc "Offline fitting and inventory companion for EVE Online"
  homepage "https://github.com/infiquetra/mimir/"

  depends_on arch: :arm64
  depends_on macos: ">= :ventura"

  app "Vardis.app"
end
EOF
ruby -c "$work/vardis.rb" >/dev/null
cask_sha=$(digest "$work/vardis.rb")
cat > "$work/provenance.json" <<EOF
{
  "tag": "$tag",
  "commit": "$revision",
  "architecture": "arm64",
  "bundle": "com.infiquetra.vardis",
  "sha256": {
    "$name": "$sha",
    "Vardis.app/Contents/MacOS/vardis": "$binary_sha",
    "vardis.rb": "$cask_sha"
  }
}
EOF
printf '%s  %s\n' "$sha" "$name" "$cask_sha" vardis.rb "$(digest "$work/provenance.json")" provenance.json > "$work/SHA256SUMS"
for file in vardis.rb provenance.json SHA256SUMS; do
    if [[ "$command" = check ]]; then
        [[ -f "$out/$file" && ! -L "$out/$file" ]] || fail "missing $file"
        cmp -s "$work/$file" "$out/$file" || fail "invalid $file"
    else
        [[ ! -e "$out/$file" && ! -L "$out/$file" ]] || fail "metadata already exists"
        mv "$work/$file" "$out/$file"
    fi
done
echo "[release] $command $tag $revision"
cat "$out/SHA256SUMS"
