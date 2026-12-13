#!/usr/bin/env bash
# Exercise the real disk image, signature and generated Cask. Never install or
# evaluate a Cask as Ruby code. Mutate disposable copies of the local build.
set -euo pipefail
[[ $# = 2 ]] || { echo "usage: $0 TAG BUILD_DIRECTORY" >&2; exit 2; }
release="$(dirname "$0")/../release-macos.sh"
tag=$1
out=$2
"$release" check "$tag" "$out"
image="Vardis-${tag#vardis-v}-arm64.dmg"
sha=$(shasum -a 256 < "$out/$image" | awk '{print $1}')
"$release" verify-download "$tag" "$out/$image" "$sha"
(cd "$out" && shasum -a 256 -c SHA256SUMS)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
copy="$work/Pilot Name"
mkdir "$copy"

refuse() {
    local expected=$1
    shift
    if "$release" "$@" > "$work/error" 2>&1; then
        echo "accepted invalid input: $expected" >&2
        exit 1
    fi
    grep -Fq "$expected" "$work/error" || { cat "$work/error" >&2; exit 1; }
    echo "refused: $expected"
}

cp "$out/$image" "$out/SHA256SUMS" "$out/provenance.json" "$out/vardis.rb" "$copy"
printf '\n' >> "$copy/vardis.rb"
refuse 'invalid vardis.rb' check "$tag" "$copy"
printf 'corrupt' >> "$copy/$image"
refuse 'download checksum mismatch' verify-download "$tag" "$copy/$image" "$sha"
refuse 'disk image checksum mismatch' check "$tag" "$copy"
refuse 'download expired' verify-download "$tag" "$out/$image" "$sha" 1

ditto "$out/Vardis.app" "$work/Vardis.app"
codesign --verify --deep --strict "$work/Vardis.app"
printf 'tampered' >> "$work/Vardis.app/Contents/Resources/AppIcon.icns"
refuse 'invalid application signature' image "$tag" "$work"
test ! -e "$work/$image"
