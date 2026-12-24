"""Is one traffic share per hull fair for every high-security system?
Compares the hulls lost to declared wars, where attackers do not pick by cargo, on the
routes between trade hubs with those lost elsewhere. Needs data/grid.npz and data/losses.pkl."""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from routes import *

s = Data()
d = pd.read_pickle(B + "data/losses.pkl")
d = d[(d.band == "high") & (d.gate_km < 250)]
index = {sysd[int(i)][0]: j for j, i in enumerate(s.ids)}
hubs = [index[x] for x in ("Jita", "Amarr", "Dodixie", "Rens", "Hek")]
back = Net(s).paths(1.0 + 1000.0 * (s.band != 0), hubs)
on_route = np.zeros(s.m, bool)
for i, a in enumerate(hubs):
    for b in hubs:
        if a != b:
            on_route[walk(back[i], a, b)] = True
for why in ("war in high", "travel"):
    x = d[d.why == why]
    p = on_route[x.si.to_numpy()]
    for hull in CL[:-1]:
        m = (x.cls == hull).to_numpy()
        ratio = m[p].mean() / max(m[~p].mean(), 1e-9)
        print(
            f"{why:12} {hull:13} on trade routes {m[p].sum()}/{p.sum()} elsewhere {m[~p].sum()}/{(~p).sum()} ratio {ratio:.2f}"
        )
