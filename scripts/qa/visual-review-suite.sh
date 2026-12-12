#!/usr/bin/env bash
# Build the four reference twins and evaluate each Vardis demo view on the guest.
set +x
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: visual-review-suite.sh [--dry-run] [--compare-typesafe] [--app PATH]
                             [--mockup PATH] [--view NAME]
By default capture eleven views and review the seven with matching mockups.
--app accepts a bundle built from this revision. --mockup selects the reference index.html.
Exit 1 includes completed reviews with findings. A degraded review stops the suite with exit 2.
EOF
}

root="$(cd "$(dirname "$0")/../.." && pwd)"
# Resolve siblings of the main checkout even when running from a /tmp worktree.
common_dir="$(git -C "$root" rev-parse --path-format=absolute --git-common-dir)"
workspace="$(dirname "$(dirname "$common_dir")")"
mockup="$workspace/mimir-context-library/platform-specs/ui-mockups/index.html"
dry_run=0
shadow=0
app=""
views=(dashboard characters skills wallet market fittings combat-aar pantry industry starmap intel)
while [[ $# -gt 0 ]]; do
    case "$1" in
        --dry-run) dry_run=1; shift ;;
        --compare-typesafe) shadow=1; shift ;;
        --app|--mockup|--view)
            [[ $# -ge 2 && -n "$2" && "$2" != --* ]] || { usage >&2; exit 2; }
            case "$1" in
                --app) app="$2" ;;
                --mockup) mockup="$2" ;;
                --view) views=("$2") ;;
            esac
            shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done

reference_view() {
    case "$1" in
        dashboard) echo deck ;;
        characters|skills|wallet|market) echo capture-only ;;
        fittings|combat-aar) echo fit ;;
        pantry|industry) echo dag ;;
        starmap|intel) echo map ;;
        *) echo "No mockup mapping for view '$1'." >&2; return 2 ;;
    esac
}
for view in "${views[@]}"; do reference_view "$view" >/dev/null; done

# Resolve user-supplied paths relative to the original working directory.
[[ "$app" == /* || -z "$app" ]] || app="$PWD/$app"
[[ "$mockup" == /* ]] || mockup="$PWD/$mockup"
cd "$root"
review=""
for plugin in "${CLAUDE_PLUGIN_ROOT:-}" \
    "$HOME/.claude-company/plugins/cache/infiquetra-agent-plugins/reviews/0.4.0" \
    "$workspace/infiquetra-agent-plugins/plugins/reviews"; do
    if [[ -n "$plugin" && -f "$plugin/scripts/visual_review.py" ]]; then
        review="$plugin/scripts/visual_review.py"
        break
    fi
done
if [[ -z "$review" ]]; then
    if [[ "$dry_run" == 1 ]]; then
        review="REVIEWS_PLUGIN/scripts/visual_review.py"
    else
        echo "Cannot find visual_review.py. Set CLAUDE_PLUGIN_ROOT to the reviews plugin." >&2
        exit 2
    fi
fi

run() {
    if [[ "$dry_run" == 1 ]]; then
        printf '%q ' "$@"
        printf '\n'
    else
        "$@"
    fi
}

primary=.reviews/visual
secondary=.reviews/visual-typesafe
refs="$primary/_references"
sha="$(git rev-parse HEAD)"
captures="$primary/_captures/$sha"
branch="$(git rev-parse --abbrev-ref HEAD)"
if [[ -z "$app" ]]; then
    bundle="<temporary-directory>"
    if [[ "$dry_run" == 0 ]]; then
        bundle="$(mktemp -d)"
        trap 'rm -rf -- "$bundle"' EXIT
    fi
    run scripts/bundle-macos.sh --no-install --out-dir "$bundle"
    app="$bundle/Vardis.app"
fi

# An older executable could ignore --version and open a window on the host.
# Read the embedded version string without ever launching the app here.
binary="$app/Contents/MacOS/vardis"
if [[ "$dry_run" == 0 ]]; then
    if [[ ! -x "$binary" ]] || ! LC_ALL=C grep -aFq "(git $sha)" "$binary"; then
        echo "Refusing unstamped or stale Vardis binary. Expected $sha." >&2
        exit 2
    fi
    digest="$(shasum -a 256 "$binary")"
fi

for view in "${views[@]}"; do
    run scripts/qa/utm-smoke.sh --view "$view" --window-size 1440x900 \
        --app "$app" --out-dir "$captures" --git-sha "$sha" --git-branch "$branch"
done

# Check the complete set before submitting any candidate for evaluation.
if [[ "$dry_run" == 0 ]]; then
    python3 - "$captures" "$sha" "${digest%% *}" "${views[@]}" <<'PY'
import hashlib
import json
from pathlib import Path
import sys

root, sha, digest, *views = sys.argv[1:]
seen = {}
for view in views:
    candidate = Path(root) / f"{view}-1440x900"
    meta = json.loads(candidate.with_suffix(".capture.json").read_text())
    if (meta.get("view"), meta.get("git_sha"), meta.get("binary_sha256")) != (view, sha, digest):
        print(f"Invalid binary or revision for {view}", file=sys.stderr)
        sys.exit(2)
    key = hashlib.sha256(candidate.with_suffix(".png").read_bytes()).hexdigest()
    if key in seen:
        print(f"Identical captures for {seen[key]} and {view}: {key}", file=sys.stderr)
        sys.exit(2)
    seen[key] = view
PY
fi
if [[ "${#views[@]}" == 1 && "$(reference_view "${views[0]}")" == capture-only ]]; then
    exit 0
fi

run python3 scripts/qa/export-tokens.py --out "$refs/tokens.json"
run python3 scripts/qa/render-mockup-refs.py --mockup "$mockup" --out-dir "$refs"
for ref in deck fit dag map; do
    run python3 "$review" index-ref --reference "$refs/$ref.png" --tokens "$refs/tokens.json" \
        --bounds "$refs/$ref-bounds.json" --out "$refs/$ref-twin.json"
done

shadow_review() (
    if [[ "$dry_run" == 0 ]]; then
        TYPESAFE_API_KEY="$(security find-generic-password -s com.jefcox.shell-env -a TYPESAFE_API_KEY -w)" || return 2
        [[ -n "$TYPESAFE_API_KEY" ]] || return 2
        export TYPESAFE_API_KEY
    fi
    run python3 "$review" evaluate "$@" --provider typesafe --allow-typesafe-images \
        --out-root "$secondary" --ledger-dir "$secondary/_ledger"
)

# Score failures still have valid packets. Finish the paired evaluations and report
# findings after all views. A missing input, credential or provider stops immediately.
result=0
record_failure() {
    [[ "$1" == 1 ]] || exit "$1"
    result=1
}
for view in "${views[@]}"; do
    ref="$(reference_view "$view")"
    [[ "$ref" != capture-only ]] || continue
    candidate="$captures/$view-1440x900"
    args=(--view "$view" --reference "$refs/$ref.png" --candidate "$candidate.png"
        --twin "$refs/$ref-twin.json" --tokens "$refs/tokens.json" --capture-meta "$candidate.capture.json")
    args+=(--bounds "$captures/$view-bounds.json")
    # Retain the existing credential profile name in ai-keys.
    run ai-keys run alidade -- python3 "$review" evaluate "${args[@]}" \
        --provider liquid --model d1.2-ultra --out-root "$primary" --ledger-dir "$primary/_ledger" || record_failure "$?"
    if [[ "$shadow" == 1 ]]; then shadow_review "${args[@]}" || record_failure "$?"; fi
done
exit "$result"
