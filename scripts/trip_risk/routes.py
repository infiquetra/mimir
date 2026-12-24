"""Route test on held-out hours. Realised risk of a route = sum over entered systems of (travel losses / jumps) in the hour travelled.
That ratio is an unbiased estimate of the average per-jump loss rate whatever the forecast said."""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from glm import *
import scipy.sparse as sp
from scipy.sparse.csgraph import dijkstra


def jump_equiv(sc):
    return np.select([sc < 0.25, sc < 0.45, sc < 0.75], [0, 2, 5], 10)


class Net:
    def __init__(n, s):
        n.s = s
        c = s.adj.tocoo()
        n.r, n.c = c.row, c.col

    def paths(n, cost, src):  # cost of entering each system
        g = sp.csr_matrix((np.maximum(cost[n.c], 1e-9), (n.r, n.c)), shape=(n.s.m, n.s.m))
        return dijkstra(g, indices=src, return_predecessors=True)[1]


def walk(pr, a, b):
    p = [b]
    while p[-1] != a:
        q = pr[p[-1]]
        if q < 0:
            return None
        p.append(q)
    return p[::-1][1:]  # systems entered


def simulate(
    s, predict, d0, d1, pairs, frozen, rng, nslot=250, minutes=1.0, lams=(30, 100, 300, 1000), lag=2
):
    """predict(df)->rate; pairs: list of (name, list of (src,dst)). lam = extra minutes accepted per 1% lower chance of loss is lam/100."""
    net = Net(s)
    hi = s.band == 0
    out = []
    tb = {}
    for t in range(nslot):
        k = int(rng.integers(d0 * 24 + 50, d1 * 24 - 6))
        if not all(s.ok[k : k + 3]):
            continue
        e = frozen if frozen is not None else k // 24 - lag
        if e not in tb:
            tb = {e: s.table(e, 90)}
        f = features(s, k, tb[e], s.table(max(1, k // 24 - 1), 7))
        df = pd.DataFrame({q: np.asarray(f[q], "f8") for q in NAMES})
        p = predict(df)
        J = s.J[k : k + 3].sum(0)
        Y = s.Y[k : k + 3].sum(0)
        real = np.where(
            J > 0, Y / np.maximum(J, 0.5), 0.0
        )  # three-hour window, forecast made at its start
        sc = app_score(f["S"])
        base = 1.0 + 0 * p
        W = {
            "shortest": base,
            "safest mode": base + 1000.0 * (~hi),
            "safest mode + avoid threatened": base + 1000.0 * (~hi) + jump_equiv(sc),
            "shortest + avoid threatened": base + jump_equiv(sc),
            "avoid any system with 5+ kills": base
            + 1000.0 * (~hi)
            + 10 * (np.nan_to_num(f["S"]) >= 5),
        }
        for l in lams:
            W[f"forecast, {l} min per loss"] = base + l * p / minutes
        for name, pp in pairs:
            src = sorted({a for a, _ in pp})
            si = {a: i for i, a in enumerate(src)}
            for w, c in W.items():
                pr = net.paths(c, src)
                for a, b in pp:
                    q = walk(pr[si[a]], a, b)
                    if q is None:
                        continue
                    q = np.array(q)
                    out.append((name, w, k, a, b, len(q), p[q].sum(), real[q].sum(), hi[q].all()))
    return pd.DataFrame(
        out, columns=["set", "way", "k", "a", "b", "jumps", "said", "was", "allhigh"]
    )


def simulate_shipped(s, t, d0, d1, pairs, rng, nslot=250, lams=(300, 1000, 3000)):
    net = Net(s)
    hi = s.band == 0
    out = []
    for z in range(nslot):
        k = int(rng.integers(d0 * 24 + 26, d1 * 24 - 6))
        if not all(s.ok[k : k + 3]):
            continue
        f = features(s, k, t.tab, None)
        df = pd.DataFrame({q: np.asarray(f[q], "f8") for q in NAMES})
        pl, po = t.rate(df, True), t.rate(df, False)
        J = s.J[k : k + 3].sum(0)
        Y = s.Y[k : k + 3].sum(0)
        real = np.where(J > 0, Y / np.maximum(J, 0.5), 0.0)
        sc = app_score(f["S"])
        W = {
            "app: Shortest": (1.0 + 0 * pl, pl),
            "app: Shortest + avoid threatened": (1.0 + jump_equiv(sc), pl),
            "app: Safest": (1.0 + 1000.0 * (~hi), pl),
            "app: Safest + avoid threatened": (1.0 + 1000.0 * (~hi) + jump_equiv(sc), pl),
            "avoid systems with kills last hour": (1.0 + 10 * (np.nan_to_num(f["S"]) >= 1), pl),
            "forecast offline, 1000 jumps per loss": (1.0 + 1000 * po, po),
        }
        for l in lams:
            W[f"forecast, {l} jumps per loss"] = (1.0 + l * pl, pl)
        for name, pp in pairs:
            src = sorted({a for a, _ in pp})
            si = {a: i for i, a in enumerate(src)}
            for w, (c, p) in W.items():
                pr = net.paths(c, src)
                for a, b in pp:
                    q = walk(pr[si[a]], a, b)
                    if q is None:
                        continue
                    q = np.array(q)
                    out.append((name, w, k, a, b, len(q), p[q].sum(), real[q].sum(), hi[q].all()))
    return pd.DataFrame(
        out, columns=["set", "way", "k", "a", "b", "jumps", "said", "was", "allhigh"]
    )


def summary(r):
    g = r.groupby(["set", "way"], sort=False).agg(
        trips=("k", "size"), jumps=("jumps", "mean"), said=("said", "mean"), was=("was", "mean")
    )
    d = r.assign(d=r.k // 24).groupby(["set", "way", "d"]).was.mean().unstack()
    g["se"] = (d.std(axis=1) / np.sqrt(d.notna().sum(axis=1))).reindex(g.index)
    for c in ("said", "was", "se"):
        g[c + " /1000"] = (g[c] * 1000).round(2)
    return g.drop(columns=["said", "was", "se"]).round(1 if 0 else 2)


def make_pairs(s, rng, n=40):
    nm = {sysd[int(i)][0]: j for j, i in enumerate(s.ids)}
    hubs = [nm[x] for x in ("Jita", "Amarr", "Dodixie", "Rens", "Hek")]
    hs = [(a, b) for a in hubs for b in hubs if a != b]
    H = np.flatnonzero((s.band == 0))
    L = np.flatnonzero(s.band == 1)
    Z = np.flatnonzero(s.band == 2)
    comp = sp.csgraph.connected_components(s.adj)[1]
    big = np.bincount(comp).argmax()
    f = lambda x: x[comp[x] == big]
    H, L, Z = f(H), f(L), f(Z)
    d = dijkstra(s.adj, indices=H[::1], unweighted=True)

    def rp(A, B, n, lo, hi_):
        o = []
        while len(o) < n:
            a, b = int(rng.choice(A)), int(rng.choice(B))
            dd = dijkstra(s.adj, indices=a, unweighted=True)[b]
            if lo <= dd <= hi_:
                o.append((a, b))
        return o

    return [
        ("trade hub to trade hub", hs),
        ("high to low", rp(H, L, n, 8, 25)),
        ("high to null", rp(H, Z, n, 10, 35)),
        ("null to null", rp(Z, Z, n, 8, 30)),
    ]


def trips(r, ways=("app: Shortest", "forecast, 1000 jumps per loss")):
    """whole trips: said against happened, by band of the odds shown"""
    o = []
    ed = [0, 1 / 3000, 1 / 1000, 1 / 300, 1 / 100, 1 / 30, 1]
    for w in ways:
        q = r[r.way == w]
        b = np.digitize(1 - np.exp(-q.said), ed) - 1
        for z in range(len(ed) - 1):
            x = q[b == z]
            if len(x) > 30:
                d = x.assign(d=x.k // 24).groupby("d").agg(a=("said", "sum"), c=("was", "sum"))
                g = np.random.default_rng(2)
                bs = [
                    (lambda u: u.c.sum() / u.a.sum())(d.iloc[g.integers(0, len(d), len(d))])
                    for _ in range(200)
                ]
                o.append(
                    (
                        w,
                        f"1 in {1 / ed[z + 1]:.0f} or safer"
                        if z == 0
                        else f"1 in {1 / ed[z + 1]:.0f} to {1 / ed[z]:.0f}",
                        len(x),
                        f"1 in {1 / x.said.mean():.0f}",
                        f"1 in {1 / max(x.was.mean(), 1e-9):.0f}",
                        round(x.was.sum() / x.said.sum(), 2),
                        round(np.quantile(bs, 0.025), 2),
                        round(np.quantile(bs, 0.975), 2),
                    )
                )
    return pd.DataFrame(o, columns=["way", "band", "trips", "said", "was", "ratio", "lo", "hi"])
