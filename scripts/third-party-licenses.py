#!/usr/bin/env python3
"""Write the licence notices of every library inside a released Vardis binary.

usage: third-party-licenses.py TARGET_TRIPLE OUTPUT

Reads Cargo's own dependency graph for one target, skips libraries used only
to build or test, and copies the licence files each library ships with.
"""

import json
import pathlib
import subprocess
import sys

NAMES = ("license", "licence", "copying", "copyright", "notice", "ofl", "ufl", "unlicense")


def shipped(metadata):
    """Every package reachable from Vardis through ordinary dependencies."""
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    root = metadata["resolve"]["root"]
    seen, queue = set(), [root]
    while queue:
        current = queue.pop()
        if current in seen:
            continue
        seen.add(current)
        for dep in nodes[current]["deps"]:
            if any(kind["kind"] is None for kind in dep["dep_kinds"]):
                queue.append(dep["pkg"])
    seen.discard(root)
    return [package for package in metadata["packages"] if package["id"] in seen]


def notices(package):
    folder = pathlib.Path(package["manifest_path"]).parent
    files = [
        path
        for pattern in ("*", "*/*", "*/*/*")
        for path in folder.glob(pattern)
        if path.is_file()
        and path.name.lower().startswith(NAMES)
        and path.suffix.lower() in ("", ".txt", ".md", ".apache", ".mit")
    ]
    declared = package.get("license_file")
    if declared and (folder / declared).is_file():
        files.append(folder / declared)
    texts = (path.read_text("utf-8", "replace").replace("\r\n", "\n").strip() for path in files)
    return {text for text in texts if text}


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    target, output = sys.argv[1:]
    root = pathlib.Path(__file__).resolve().parent.parent
    command = ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target]
    metadata = json.loads(subprocess.run(command, cwd=root, check=True, stdout=subprocess.PIPE).stdout)
    packages = sorted(shipped(metadata), key=lambda p: (p["name"], p["version"]))
    if len(packages) < 100:
        sys.exit("the dependency graph looks incomplete")

    lines = ["Vardis includes the open-source libraries below.", ""]
    users = {}
    for package in packages:
        terms = package.get("license")
        found = notices(package)
        if not terms and not found:
            sys.exit(f"no licence found for {package['name']} {package['version']}")
        label = f"{package['name']} {package['version']}"
        lines.append(f"{label} - {terms or 'see its notice below'} - {package.get('repository') or 'crates.io'}")
        for text in found:
            users.setdefault(text, []).append(label)
    for text, labels in sorted(users.items(), key=lambda item: item[1]):
        lines += ["", "=" * 78, ", ".join(labels), "=" * 78, "", text]
    pathlib.Path(output).write_text("\n".join(lines) + "\n", "utf-8", newline="\n")
    print(f"[licenses] {len(packages)} libraries, {len(users)} notices")


if __name__ == "__main__":
    main()
