"""Answers from the Python side for the shipped table, so the Rust port can be compared. Hour: a September evening."""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from score_table import *

s = Data()
t = Shipped(sys.argv[1], s)
k = dayidx(s, "2026-09-20") * 24 + 18
f = features(s, k, t.tab, None)
df = pd.DataFrame({q: np.asarray(f[q], "f8") for q in NAMES})
L, O = t.rate(df, True), t.rate(df, False)
ix = np.arange(0, s.m, int(sys.argv[3]) if len(sys.argv) > 3 else 7)
json.dump(
    dict(
        unix=int((s.t0 + k) * 3600 + 52 * 60 + 600),
        seen=int((s.t0 + k) * 3600 + 44 * 60),
        rows=[
            dict(
                id=int(s.ids[i]),
                ships=int(f["S"][i]),
                pods=int(f["P"][i]),
                jumps=int(f["W"][i]),
                live=float(f"{L[i]:.6g}"),
                offline=float(f"{O[i]:.6g}"),
            )
            for i in ix
        ],
    ),
    open(sys.argv[2], "w"),
)
print(len(ix), "systems")
