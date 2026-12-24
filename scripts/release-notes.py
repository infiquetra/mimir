#!/usr/bin/env python3
"""Print the text of a Vardis release for the downloads in one folder.

usage: release-notes.py TAG FOLDER
"""

import pathlib
import re
import sys

ROWS = [
    ("Vardis-{v}-arm64.dmg", "Mac with Apple silicon", "Open it and drag Vardis to Applications."),
    ("Vardis-{v}-windows-x64-setup.exe", "Windows 10 or 11", "Run it. It needs no administrator rights."),
    ("Vardis-{v}-windows-x64-portable.zip", "Windows, without installing", "Unpack it and open vardis.exe."),
    ("vardis_{v}_amd64.deb", "Ubuntu, Debian, Mint, Pop!_OS", "Open it with your software installer."),
    ("Vardis-{v}-linux-x86_64.tar.gz", "Any other Linux, Steam Deck", "Unpack it and run ./install.sh."),
]


def main():
    if len(sys.argv) != 3 or not re.fullmatch(r"vardis-v\d+\.\d+\.\d+", sys.argv[1]):
        sys.exit(__doc__)
    version = sys.argv[1].removeprefix("vardis-v")
    folder = pathlib.Path(sys.argv[2])
    present = {path.name for path in folder.iterdir()} - {"SHA256SUMS"}
    rows = [(name.format(v=version), who, how) for name, who, how in ROWS]
    unknown = present - {name for name, _, _ in rows}
    if unknown or not present:
        sys.exit(f"unexpected downloads: {sorted(unknown)}")
    listed = {}
    for line in (folder / "SHA256SUMS").read_text().splitlines():
        digest, name = line.split("  ", 1)
        listed[name] = digest
    if set(listed) != present:
        sys.exit("SHA256SUMS does not match the downloads")

    print("Vardis is a companion for EVE Online: ship fitting, skills, industry, market and wallet.")
    print("Choose **Try offline demo** on the first screen to look around without signing in.\n")
    print("| Your computer | Download | What to do |\n|---|---|---|")
    for name, who, how in rows:
        if name in present:
            print(f"| {who} | `{name}` | {how} |")
    if any("windows" in name for name in present):
        print("\nWindows may warn that it does not know the publisher, because the Windows files are not")
        print("signed yet. Check the file against `SHA256SUMS` first, then choose **More info** and **Run anyway**.")
    if any("linux" in name or name.endswith(".deb") for name in present):
        print("\nLinux needs a graphics driver with Vulkan and glibc 2.35 or newer.")


if __name__ == "__main__":
    main()
