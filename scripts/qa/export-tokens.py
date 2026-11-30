#!/usr/bin/env python3
"""Export Alidade's Astrometric Rust colors as a visual-review palette."""

import argparse
import json
import os
import re
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ROLE_FIELDS = {
    "background": "bg_abyss bg_deck",
    "surface": "bg_panel bg_card bg_card_elevated bg_input bg_faint bg_hover bg_brass_tint",
    "border": "stroke_hairline stroke_strong",
    "accent": "brass_sight cyan_telemetry accent_fill",
    "text": "text_primary text_muted text_disabled",
    "status": "positive negative warning danger",
    "surface_status": "positive_bg negative_bg warning_bg",
    "damage": "dmg_em dmg_thermal dmg_kinetic dmg_explosive",
    "security": "sec_high sec_low sec_null sec_wh",
}
ROLES = {name: role for role, fields in ROLE_FIELDS.items() for name in fields.split()}


def palette(source):
    # Ignore documentation examples and comments before matching the constructor.
    code = re.sub(r"/\*.*?\*/|//[^\n]*", "", source, flags=re.DOTALL)
    function = re.search(
        r"^(?P<indent>[ \t]*)pub const fn astrometric\(\) -> Self \{(?P<body>.*?)^"
        r"(?P=indent)\}",
        code,
        re.MULTILINE | re.DOTALL,
    )
    if not function:
        raise ValueError("missing DesignTokens::astrometric constructor")
    component = r"(0x[\da-fA-F]+|[0-9]+)"
    assignment = (
        r"^\s*(\w+)\s*:\s*Color32::from_rgb\(\s*"
        + r"\s*,\s*".join([component] * 3)
        + r"\s*\)\s*,"
    )
    tokens = {}
    for name, *values in re.findall(assignment, function["body"], re.MULTILINE):
        rgb = [int(v, 16 if v.startswith("0x") else 10) for v in values]
        if name in tokens or name not in ROLES or max(rgb) > 255:
            raise ValueError(f"invalid or unmapped Astrometric color {name}")
        tokens[name] = {"value": "#" + bytes(rgb).hex().upper(), "role": ROLES[name]}
    missing = ROLES.keys() - tokens.keys()
    if missing:
        raise ValueError(f"missing Astrometric colors: {', '.join(sorted(missing))}")
    return {"tolerance": 0.03, "tokens": tokens}


def check_loader(data):
    roots = []
    if os.getenv("CLAUDE_PLUGIN_ROOT"):
        roots.append(Path(os.environ["CLAUDE_PLUGIN_ROOT"]))
    for home in (".claude-company", ".codex-company", ".claude"):
        roots.append(
            Path.home() / home / "plugins/cache/infiquetra-agent-plugins/reviews/0.4.0"
        )
    for root in roots:
        scripts = root / "scripts"
        if (scripts / "design_twin.py").is_file():
            sys.path.insert(0, str(scripts))
            from design_twin import load_palette

            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "tokens.json"
                path.write_text(data, encoding="utf-8")
                load_palette(path)
            return


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, help="write JSON here (default: stdout)")
    parser.add_argument(
        "--check", action="store_true", help="validate without printing the palette"
    )
    args = parser.parse_args()
    source = (ROOT / "src/ui/tokens.rs").read_text(encoding="utf-8")
    data = json.dumps(palette(source), indent=2) + "\n"
    if args.check:
        check_loader(data)
        print(f"Validated {len(ROLES)} Astrometric colors.", file=sys.stderr)
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(data, encoding="utf-8")
    elif not args.check:
        sys.stdout.write(data)


if __name__ == "__main__":
    main()
