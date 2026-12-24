"""System-hour grid. Slot k runs from k:52 to (k+1):52, matching the edges of ESI's counting window.
Jumps in a slot come from the two snapshots whose two-hour windows contain it: (Wa+Wb)/4.
Usage: grid.py FIRST LAST"""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import *
import datetime as D, os

a, b = map(D.date.fromisoformat, sys.argv[1:3])
assert b < D.date.fromisoformat(os.environ.get("TRIP_RISK_SEAL", "2026-10-01"))
OFF = 52 * 60
ids_all = np.load(B + "data/sysids.npy")
keep = np.array([int(s) in gates and 30000000 <= s < 31000000 for s in ids_all])
ids = ids_all[keep]
ix = {int(s): i for i, s in enumerate(ids)}
days = []
d = a
while d <= b:
    days.append(str(d))
    d += D.timedelta(1)
t0 = int(D.datetime.fromisoformat(days[0] + "T00:00:00+00:00").timestamp()) // 3600
n = len(days) * 24
# snapshot grid: row h = the snapshot taken in clock hour t0+h
W = np.full((n, len(ids)), -1, "i4")
K = np.full((3, n, len(ids)), -1, "i4")
for x in days:
    p = B + f"data/hr/{x}.npz"
    if not os.path.exists(p):
        print("no hourly", x)
        continue
    z = np.load(p)
    for t, v in zip(z["jt"], z["jumps"]):
        W[t // 3600 - t0] = v[keep]
    for t, v in zip(z["kt"], z["kills"]):
        K[:, t // 3600 - t0] = v[:, keep]
print("missing snapshots jumps", (W[:, 0] < 0).sum(), "kills", (K[0, :, 0] < 0).sum(), "of", n)
# snapshot at clock hour c covers slots c-3 and c-2. slot k is covered by snapshots k+2 and k+3.
J = np.full((n, len(ids)), np.nan, "f4")
for k in range(n):
    w = [W[c] for c in (k + 2, k + 3) if c < n and W[c, 0] >= 0]
    if w:
        J[k] = sum(w) / (2.0 * len(w))
d = load([B + f"data/km/{x}.npy" for x in days if os.path.exists(B + f"data/km/{x}.npy")])
d = d[d.sys.isin(ix)]
d["slot"] = (d.t - OFF) // 3600 - t0
d["si"] = d.sys.map(ix)
d = d[(d.slot >= 0) & (d.slot < n)]
Y = np.zeros((n, len(ids)), "u2")
t = d[d.why == "travel"]
np.add.at(Y, (t.slot.to_numpy(), t.si.to_numpy()), 1)
A = np.zeros_like(Y)
s = d[(d.cls != "pod")]
np.add.at(A, (s.slot.to_numpy(), s.si.to_numpy()), 1)  # any ship loss, true hour
np.savez(B + "data/grid.npz", ids=ids, t0=t0, W=W, K=K, J=J, Y=Y, A=A)
d.to_pickle(B + "data/losses.pkl")
sec = np.array([sysd[int(i)][1] for i in ids])
ok = ~np.isnan(J[:, 0])
for nme, m in (("high", sec >= 0.45), ("low", (sec > 0) & (sec < 0.45)), ("null", sec <= 0)):
    j = J[ok][:, m].sum()
    y = Y[ok][:, m].sum()
    z = J[ok][:, m] <= 0.1
    print(
        nme,
        "jumps/day",
        int(j / ok.sum() * 24),
        "travel losses/day",
        round(y / ok.sum() * 24, 1),
        "= 1 in",
        int(j / y),
        "| losses in hours with no jumps",
        Y[ok][:, m][z].sum() / y,
    )
