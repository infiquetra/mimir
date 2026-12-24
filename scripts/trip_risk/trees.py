import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from train import *

s = Data()
a, b, c, e = [dayidx(s, x) for x in sys.argv[1:5]]
t = time.time()
tr = sample(s, a, b + 1)
te = sample(s, c, e + 1, frozen=c)
te2 = sample(s, c, e + 1, lag=2) if 1 else None
print(
    "rows",
    len(tr),
    len(te),
    "losses",
    tr.y.sum(),
    te.y.sum(),
    round(time.time() - t),
    "s",
    flush=True,
)
tr2 = sample(s, a, b + 1, lag=2)
cut = tr.k.quantile(0.8)


def go(name, cols, dtr, dte):
    v = dtr[dtr.k > cut]
    m = fit(dtr[dtr.k <= cut], cols, 1200, v)
    r = max(50, int(m.best_iteration * 1.1))
    m = fit(dtr, cols, r)
    p = rate(m, dte, cols)
    return m, p, r


res = {}
y, w, j = te.y.to_numpy(), te.w.to_numpy(), te.j.to_numpy()


def report(n, p, df=te):
    y, w, j = df.y.to_numpy(), df.w.to_numpy(), df.j.to_numpy()
    d0 = res.setdefault("d0", None)
    print(
        f"{n:34} ratio {y.sum() / (p * j * w).sum():.3f} dev {dev(y, p * j, w):.0f} all {top(p, df)} high {top(p, df, band=0)} low {top(p, df, band=1)} null {top(p, df, band=2)}",
        flush=True,
    )


report(
    "band average",
    np.exp(te.lr * 0 + np.log(np.array([1 / 22471, 1 / 355, 1 / 753]))[te.band.astype(int)]),
)
report("table, frozen (system)", np.exp(te.lr))
report("table, frozen (system x 4h)", np.exp(te.lrb))
report("table, 2 days old (system x 4h)", np.exp(te2.lrb), te2)
for n, cols, dtr, dte in (
    ("A offline trees", OFFLINE, tr, te),
    ("B + ESI snapshot", OFFLINE + SNAP, tr, te),
    ("C + daily refresh", OFFLINE + SNAP + DAILY, tr2, te2),
    ("D + live losses", OFFLINE + SNAP + DAILY + FEED, tr2, te2),
):
    m, p, r = go(n, cols, dtr, dte)
    report(n + f" ({r})", p, dte)
    m.save_model(B + f"data/model_{n[0]}.txt")
    res[n[0]] = (p, dte)


def rank(n, x, df=te):
    print(
        f"{n:34} all {top(x, df)} high {top(x, df, band=0)} low {top(x, df, band=1)} null {top(x, df, band=2)}"
    )


rank("app score today", app_score(te.S))
rank('ESI ship kills "last hour"', np.nan_to_num(te.S))
rank("ESI kills / jumps", np.nan_to_num(te.kpj))
rank("true losses last hour (live feed)", te.A1.to_numpy() + 0.0)
rank("live losses last hour / usual jumps", (te.A1 / np.exp(te.ljb)).to_numpy())
for q in "ABD":
    print(q)
    print(bands(res[q][0], res[q][1]).to_string())
