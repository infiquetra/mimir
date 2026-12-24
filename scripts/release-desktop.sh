#!/usr/bin/env bash
# Turn a finished Vardis binary into the files players download. This script
# builds no code, needs no credentials and publishes nothing.
set -euo pipefail
umask 022
fail() { echo "[release] $*" >&2; exit 1; }
usage() {
    fail "usage: $0 linux TAG BINARY NOTICES OUT | windows TAG EXE NOTICES OUT | sums TAG OUT"
}

[[ $# -ge 3 ]] || usage
command=$1
tag=$2
root=$(cd "$(dirname "$0")/.." && pwd)
bash "$root/scripts/release-macos.sh" validate-tag "$tag"
version=${tag#vardis-v}
revision=$(git -C "$root" rev-parse --verify HEAD)
SOURCE_DATE_EPOCH=$(git -C "$root" log -1 --format=%ct)
export SOURCE_DATE_EPOCH
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

inputs() {
    binary=$(realpath -e -- "$1") || fail "missing program"
    notices=$(realpath -e -- "$2") || fail "missing library notices"
    [[ -s "$notices" ]] || fail "empty library notices"
    LC_ALL=C grep -aFq "Vardis $version (git $revision)" "$binary" || fail "the program was built from another revision"
    mkdir -p -- "$3"
    out=$(cd -- "$3" && pwd -P)
}

icon() {
    # Largest size first in the source, so every smaller size stays sharp.
    python3 - "$root/assets/windows/vardis.ico" "$1" "$2" <<'PY'
import struct, sys
data = open(sys.argv[1], "rb").read()
want = int(sys.argv[2]) % 256
for i in range(struct.unpack_from("<H", data, 4)[0]):
    width, _, _, _, _, _, size, offset = struct.unpack_from("<BBBBHHII", data, 6 + 16 * i)
    if width == want and data[offset:offset + 4] == b"\x89PNG":
        open(sys.argv[3], "wb").write(data[offset:offset + size])
        break
else:
    sys.exit("icon size missing")
PY
}

linux() {
    inputs "$@"
    [[ "$(od -An -tx1 -N5 "$binary" | tr -d ' ')" = 7f454c4602 ]] || fail "expected a 64-bit Linux program"
    [[ "$(od -An -tu2 -j18 -N2 "$binary" | tr -d ' ')" = 62 ]] || fail "expected an x86-64 program"
    local glibc
    glibc=$(objdump -T "$binary" | grep -oE 'GLIBC_[0-9.]+' | sort -Vu | tail -n 1)
    glibc=${glibc#GLIBC_}
    [[ -n "$glibc" ]] || fail "cannot read the system library version"

    # Any distribution: unpack it, then run it in place or run install.sh.
    local name="Vardis-$version-linux-x86_64" dir
    dir="$work/$name"
    mkdir "$dir"
    install -m 755 "$binary" "$dir/vardis"
    install -m 755 "$root/packaging/linux/install.sh" "$dir/install.sh"
    install -m 644 "$root/packaging/linux/Vardis.desktop" "$dir/Vardis.desktop"
    install -m 644 "$root/LICENSE" "$dir/LICENSE.txt"
    install -m 644 "$notices" "$dir/THIRD-PARTY-LICENSES.txt"
    icon 256 "$dir/vardis.png"
    tar -C "$work" --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$SOURCE_DATE_EPOCH" \
        -cf - "$name" | gzip -9n > "$out/$name.tar.gz"

    # Debian, Ubuntu, Mint and Pop!_OS.
    local deb="$work/deb" doc
    doc="$deb/usr/share/doc/vardis"
    mkdir -p "$deb/DEBIAN" "$deb/usr/bin" "$deb/usr/share/applications" "$doc"
    install -m 755 "$binary" "$deb/usr/bin/vardis"
    install -m 644 "$root/packaging/linux/Vardis.desktop" "$deb/usr/share/applications/Vardis.desktop"
    local size
    for size in 48 64 128 256; do
        mkdir -p "$deb/usr/share/icons/hicolor/${size}x${size}/apps"
        icon "$size" "$deb/usr/share/icons/hicolor/${size}x${size}/apps/vardis.png"
    done
    {
        echo "Vardis $version, https://github.com/infiquetra/mimir"
        echo "Source revision: $revision"
        echo
        cat "$root/LICENSE"
    } > "$doc/copyright"
    gzip -9nc "$notices" > "$doc/THIRD-PARTY-LICENSES.txt.gz"
    # The window, graphics and keyboard libraries are opened while running,
    # so nothing in the program file itself reveals them.
    cat > "$deb/DEBIAN/control" <<EOF
Package: vardis
Version: $version
Architecture: amd64
Maintainer: Infiquetra <infiquetra@users.noreply.github.com>
Section: games
Priority: optional
Homepage: https://github.com/infiquetra/mimir
Installed-Size: $(du -sk --apparent-size "$deb/usr" | cut -f1)
Depends: libc6 (>= $glibc), libgcc-s1, libdbus-1-3, libvulkan1, libwayland-client0, libx11-6, libx11-xcb1, libxcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0
Recommends: mesa-vulkan-drivers, gnome-keyring | kwalletmanager
Description: Companion for EVE Online
 Ship fitting, skills, industry, market and wallet planning for EVE Online.
 Sign in with EVE, or explore the offline demo without an account.
EOF
    find "$deb" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +
    dpkg-deb --root-owner-group -Zxz --build "$deb" "$out/vardis_${version}_amd64.deb" >/dev/null
    echo "[release] Linux packages ready. They need glibc $glibc or newer."
}

windows() {
    inputs "$@"
    [[ "$(head -c 2 "$binary")" = MZ ]] || fail "expected a Windows program"
    local source="$work/Vardis"
    mkdir "$source"
    install -m 644 "$binary" "$source/vardis.exe"
    # Windows text files open cleanly everywhere with CRLF line ends.
    sed 's/$/\r/' "$root/LICENSE" > "$source/LICENSE.txt"
    sed 's/$/\r/' "$notices" > "$source/THIRD-PARTY-LICENSES.txt"
    find "$source" -exec touch -d "@$SOURCE_DATE_EPOCH" {} +
    (cd "$work" && TZ=UTC zip -X -q -9 "$out/Vardis-$version-windows-x64-portable.zip" \
        Vardis/vardis.exe Vardis/LICENSE.txt Vardis/THIRD-PARTY-LICENSES.txt)
    cp "$root/assets/windows/vardis.ico" "$source/vardis.ico"
    makensis -V2 -WX "-DVERSION=$version" "-DSOURCE=$source" \
        "-DOUTPUT=$out/Vardis-$version-windows-x64-setup.exe" "$root/packaging/windows/vardis.nsi"
    # The program alone compresses to well over this.
    [[ "$(stat -c %s "$out/Vardis-$version-windows-x64-setup.exe")" -gt 5000000 ]] || fail "the installer is incomplete"
    echo "[release] Windows packages ready"
}

case "$command" in
    linux) [[ $# = 5 ]] || usage; linux "$3" "$4" "$5" ;;
    windows) [[ $# = 5 ]] || usage; windows "$3" "$4" "$5" ;;
    sums)
        [[ $# = 3 ]] || usage
        cd -- "$3"
        shopt -s nullglob
        files=(Vardis-"$version"-* vardis_"$version"_*)
        [[ ${#files[@]} -gt 0 ]] || fail "nothing to list"
        sha256sum -- "${files[@]}" > SHA256SUMS
        cat SHA256SUMS
        ;;
    *) usage ;;
esac
