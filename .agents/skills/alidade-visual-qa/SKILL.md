---
name: alidade-visual-qa
description: "Verify Alidade UI, accessibility and Metal rendering with Tier 1 headless egui_kittest snapshots and Tier 2 window captures on macos-test-03. Run the paired visual review suite against the Astrometric mockups before merging visual changes."
---

# Alidade Two-Tier Visual & GUI Verification

Every change to `src/ui/`, `src/app/shell.rs`, theme tokens, or `wgpu` shaders must be proven visually and interactively—never merged on `cargo check` alone.

> **Host desktop isolation.** Run Tier 1 headlessly on the host. Launch Alidade, capture native windows, and drive desktop input only inside an allowlisted UTM guest.

## Tier 1: Headless `egui_kittest` + AccessKit Gate (Host & CI)

Use `egui_kittest` for deterministic headless rendering and semantic widget checks.

1. **Semantic AccessKit Queries**: Drive views through labels (`harness.get_by_label(...)`), never brittle pixel coordinates, for standard controls. `egui_kittest` panics if an interactive widget lacks an accessible label—treat every missing label on icon-only EVE buttons or slot controls as a bug.
2. **Deterministic Snapshot Diffs**:
   - Use the harness's fixed frame step, disabled cursor blink, bundled demo fixtures, and single-sample rendering for Linux snapshot comparisons. The thresholds live in `kittest.toml`.
   - Check labels for raw numeric EVE IDs and verify layout bounds at the harness viewports of `1280x800` and `1440x900`.

## Tier 2 guest capture and visual review

Use `macos-test-03` for the native Metal window. The verifier owns one build and capture at a time. The capture script checks the remote hostname, acquires the guest lock, and launches the bundled demo at the requested logical size. To use the alternate `macos-test-02` guest, the host's Heimdall runner lock must be free.

Build a bundle for the revision under review, then capture a single view:

```sh
export CARGO_TARGET_DIR=/tmp/alidade-shared-target
round=$(mktemp -d)
scripts/bundle-macos.sh --no-install --out-dir "$round"
scripts/qa/utm-smoke.sh --app "$round/Alidade.app" --view fittings \
    --window-size 1440x900 --git-sha "$(git rev-parse HEAD)" \
    --git-branch "$(git rev-parse --abbrev-ref HEAD)" --out-dir "$round"
```

Inspect the window PNG, its `.capture.json` sidecar, the accessibility tree, and any bounds file together. The sidecar records the guest, view, revision, window ID, backing scale, and verified PNG dimensions. The Swift capture helper requires guest Accessibility permission. For manual canvas interactions, use the container's accessibility position and size to aim clicks or drags inside the guest.

For a review of all seven workspaces, run the suite from the checkout that produced the bundle:

```sh
scripts/qa/visual-review-suite.sh --dry-run --compare-typesafe
scripts/qa/visual-review-suite.sh --app "$round/Alidade.app" --compare-typesafe
```

The suite renders the four Astrometric mockups with headless Chrome, indexes the references against the Rust palette, and captures each candidate once. Liquid AI writes the primary review to `.reviews/visual/<view>/`. The optional TypeSafe comparison uses the same PNG and writes to `.reviews/visual-typesafe/<view>/`. Each root has its own verdict ledger. Exit 1 signals review findings after evaluation. Exit 2 from the evaluator means a degraded run and stops the suite. Open the contact sheet and report for each view before sign-off.
