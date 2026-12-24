"""Score a shipped table file on a date range, using only what the app would have known at the time.
score_table.py TABLE.psv FIRST LAST [--routes N] [--json out.json]
Needs data/km and data/hr reduced for the range (plus one day before) and data/grid.npz built over it."""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from routes import *
import classmix, json

OFF = 52 * 60
ORDER = [
    "one",
    "rate",
    "jumps",
    "gateway",
    "gaterate",
    "ships",
    "pods",
    "traffic",
    "quiet",
    "surprise",
    "podshare",
]


class Shipped:
    def __init__(t, path, s):
        t.live = np.zeros((3, len(ORDER)))
        t.off = np.zeros((3, len(ORDER)))
        t.hull = {}
        t.cargo = {}
        m = s.m
        t.rb = np.zeros((6, m))
        t.jb = np.zeros((6, m))
        t.ks = np.zeros(m)
        t.kp = np.zeros(m)
        t.ps = np.zeros((m, 4))
        seen = np.zeros(m, bool)
        for l in open(path):
            if l[0] == "#" or not l.strip():
                continue
            c = l.strip().split("|")
            k = c[0]
            if k == "trained":
                t.span = c[1:]
            elif k == "centre":
                t.cen = np.array(c[1:], float)
            elif k in ("live", "offline"):
                (t.live if k == "live" else t.off)[int(c[1])] = np.array(c[2:], float)
            elif k == "hull":
                t.hull[c[1]] = np.array(c[2:], float)
            elif k == "cargo_edges":
                t.edges = np.array(c[1:], float)
            elif k == "cargo":
                t.cargo[c[1]] = np.array(c[2:], float)
            else:
                i = s.ix.get(int(k))
                v = np.array(c[2:], float)
                seen[i] = True
                t.rb[:, i] = np.exp(v[:6] / 100)
                t.jb[:, i] = v[6:12]
                t.ks[i], t.kp[i] = v[12:14]
                t.ps[i] = v[14:] / 1000
        assert seen.all()
        t.tab = dict(r=t.rb.mean(0), rb=t.rb, jb=t.jb, ks=t.ks, kp=t.kp, all=0 * t.ks)

    def N(t):
        return [f"{o}|{q}" for o in ORDER for q in range(3)]

    def rate(t, df, live=True):
        be = dict(zip(t.N(), (t.live if live else t.off).T.ravel()))
        X, N = terms_c(df, t.cen, live)
        return np.exp(np.clip(X @ np.array([be[n] for n in N]), -6, 6) + df.lrb.to_numpy())


def terms_c(df, cen, live):
    return terms(df, live)  # centre constants are the same in glm.terms and the file


def bybucket(p, df, col, q, names=None):
    e = (df.j * df.w).to_numpy()
    y = df.y.to_numpy()
    o = []
    for lo, hi in zip(q[:-1], q[1:]):
        m = (df[col] >= lo) & (df[col] < hi)
        m = m.to_numpy()
        if e[m].sum() > 0:
            o.append(
                (
                    f"{lo}-{hi}",
                    int(e[m].sum()),
                    int(y[m].sum()),
                    round(y[m].sum() / (e[m] * p[m]).sum(), 2),
                )
            )
    return o


def rows(s, d0, d1, tab, keep0=0.02):
    """like train.sample but against a fixed table, any date range"""
    out = {n: [] for n in NAMES}
    ex = {k: [] for k in "y j w k i".split()}
    rng = np.random.default_rng(9)
    zero = dict(tab)
    for day in range(d0, d1):
        for h in range(24):
            k = day * 24 + h
            if k < 26 or k + 3 >= s.n or not s.ok[k]:
                continue
            j = s.J[k]
            y = s.Y[k].astype("f4")
            p = np.minimum(1, keep0 + j / 500.0)
            p[y > 0] = 1
            m = (rng.random(s.m) < p) & ((j > 0) | (y > 0))
            f = features(s, k, tab, None)
            for n in NAMES:
                out[n].append(np.asarray(f[n], "f4")[m])
            for a, b in zip(
                "y j w k i".split(),
                (y[m], np.maximum(j[m], 0.25), 1 / p[m], np.full(m.sum(), k), np.flatnonzero(m)),
            ):
                ex[a].append(b)
    df = pd.DataFrame({n: np.concatenate(v) for n, v in out.items()})
    for a in ex:
        df[a] = np.concatenate(ex[a])
    return df


def line(n, x, df):
    print(
        f"{n:44} all {top(x, df)} high {top(x, df, band=0)} low {top(x, df, band=1)} null {top(x, df, band=2)}",
        flush=True,
    )


if __name__ == "__main__":
    s = Data()
    path, a, b = sys.argv[1:4]
    d0, d1 = dayidx(s, a), dayidx(s, b) + 1
    t = Shipped(path, s)
    print("table", t.span, "scored on", a, "to", b)
    df = rows(s, d0, d1, t.tab)
    L = t.rate(df, True)
    O = t.rate(df, False)
    y = df.y.to_numpy()
    e = (df.j * df.w).to_numpy()
    print("jumps", int(e.sum()), "losses", int(y.sum()))
    for n, p in (("offline table", O), ("table + public counts", L)):
        print(f"\n== {n}: total was/said {y.sum() / (e * p).sum():.3f}")
        print(bands(p, df).to_string())
        for q, bn in enumerate(("high", "low", "null")):
            m = (df.band == q).to_numpy()
            print(
                bn,
                "was/said",
                round(y[m].sum() / (e[m] * p[m]).sum(), 3),
                "odds",
                f"1 in {e[m].sum() / y[m].sum():.0f}",
            )
        df["tj"] = np.exp(df.ljb) - 0.1
        print(
            "by usual hourly traffic (range, jumps, losses, was/said)",
            bybucket(p, df, "tj", [-1, 2, 5, 10, 20, 50, 100, 300, 1e9]),
        )
        print(
            "by actual hourly traffic, unknown beforehand",
            [z[3] for z in bybucket(p, df, "j", [0, 2, 5, 10, 20, 50, 100, 300, 1e9])],
        )
        print("by hour of day", [z[3] for z in bybucket(p, df, "hod", range(0, 25, 4))])
    print(
        "\n== ranking: share of losses inside the riskiest 1%, 5%, 10% of jumps, and chance a loss outranks a random jump"
    )
    line("forecast, offline table", O, df)
    line("forecast, table + public counts", L, df)
    line("app's score today", app_score(df.S), df)
    line('ESI kills in "last hour"', np.nan_to_num(df.S) + 0.0, df)
    line("true kills in the last hour (needs live feed)", df.A1.to_numpy() + 0.0, df)
    r = pd.read_pickle(B + "data/losses.pkl")
    lo, hi = ((s.t0 + d0 * 24) * 3600 + OFF, (s.t0 + d1 * 24) * 3600 + OFF)
    r = r[(r.t >= lo) & (r.t < hi) & (r.why == "travel")]
    # who is lost: expected against actual, by hull (victim side only; needs no traffic assumption)
    sj = np.bincount(df.i, e * L, s.m)
    GR = classmix.GR
    print("\n== losses by hull, expected / actual")
    o = []
    for c in classmix.C:
        ex = [(sj * t.ps[:, GR[c]] * t.hull[c][q])[s.band == q].sum() for q in range(3)]
        ac = [((r.cls == c) & (r.band == n)).sum() for n in classmix.BN]
        o.append([c] + [f"{x:.0f} / {z}" for x, z in zip(ex, ac)])
    print(pd.DataFrame(o, columns=["hull", "high", "low", "null"]).to_string(index=False))
    if "--routes" in sys.argv:
        n = int(sys.argv[sys.argv.index("--routes") + 1])
        rng = np.random.default_rng(11)
        R2 = simulate_shipped(s, t, d0, d1, make_pairs(s, rng), rng, n)
        print("\n== routes: losses per 1000 trips (any ship)")
        print(summary(R2).to_string())
        print("\n== whole trips, any ship")
        print(trips(R2).to_string())
        R2.to_pickle(B + "data/routes.pkl")
