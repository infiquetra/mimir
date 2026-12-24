"""Sample system-hours, fit candidates, score them. train.py TRAIN0 TRAIN1 TEST0 TEST1 [tag]"""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from feat import *
import lightgbm as lgb, datetime as D, json, time

rng = np.random.default_rng(5)


def dayidx(s, x):
    return int(D.datetime.fromisoformat(x + "T00:00:00+00:00").timestamp() // 86400) - s.t0 // 24


def sample(s, d0, d1, frozen=None, lag=30, base=90, keep0=0.012, every=1):
    """rows for days d0..d1-1. frozen: end day of a frozen table (offline app). otherwise the table ends `lag` days before."""
    out = {n: [] for n in NAMES}
    ys = []
    js = []
    ws = []
    ks = []
    ii = []
    ag = []
    tb = {}
    for day in range(d0, d1):
        lg = lag if np.isscalar(lag) else lag[day % len(lag)]
        e = frozen if frozen is not None else max(1, day - lg)
        if frozen is None and e < 20:
            continue
        if e not in tb:
            tb[e] = s.table(e, base)
        t7 = s.table(max(1, day - 1), 7)
        for h in range(0, 24, every):
            k = day * 24 + h
            if k < 48 or k + 3 >= s.n or not s.ok[k]:
                continue
            j = s.J[k]
            y = s.Y[k].astype("f4")
            p = np.minimum(1, keep0 + j / 800.0)
            p[y > 0] = 1
            m = (rng.random(s.m) < p) & ((j > 0) | (y > 0))
            f = features(s, k, tb[e], t7)
            for n in NAMES:
                out[n].append(np.asarray(f[n], "f4")[m])
            ys.append(y[m])
            js.append(np.maximum(j[m], 0.25))
            ws.append(1 / p[m])
            ks.append(np.full(m.sum(), k))
            ii.append(np.flatnonzero(m))
            ag.append(np.full(m.sum(), day - e, "f4"))
    df = pd.DataFrame({n: np.concatenate(v) for n, v in out.items()})
    df["y"] = np.concatenate(ys)
    df["j"] = np.concatenate(js)
    df["w"] = np.concatenate(ws)
    df["k"] = np.concatenate(ks)
    df["i"] = np.concatenate(ii)
    df["age"] = np.concatenate(ag)
    return df


P = dict(
    objective="poisson",
    learning_rate=0.05,
    num_leaves=31,
    min_data_in_leaf=400,
    lambda_l2=20,
    feature_fraction=0.7,
    bagging_fraction=0.8,
    bagging_freq=1,
    num_threads=1,
    verbose=-1,
    max_bin=127,
    poisson_max_delta_step=0.3,
)


def fit(df, cols, rounds=250, val=None, base="lrb", params={}):
    ds = lgb.Dataset(
        df[cols],
        df.y,
        weight=df.w,
        init_score=(np.log(df.j) + df[base]).to_numpy(),
        free_raw_data=False,
    )
    if val is None:
        return lgb.train({**P, **params}, ds, rounds)
    dv = lgb.Dataset(
        val[cols],
        val.y,
        weight=val.w,
        init_score=(np.log(val.j) + val[base]).to_numpy(),
        reference=ds,
    )
    return lgb.train(
        {**P, **params},
        ds,
        rounds,
        valid_sets=[dv],
        callbacks=[lgb.early_stopping(25, verbose=False)],
    )


def rate(b, df, cols, base="lrb"):
    return np.exp(b.predict(df[cols], raw_score=True) + df[base])


def dev(y, mu, w):
    return 2 * np.sum(w * (np.where(y > 0, y * np.log(np.maximum(y, 1e-9) / mu), 0) - (y - mu)))


def top(score, df, fr=(0.01, 0.05, 0.1), band=None):
    m = np.ones(len(df), bool) if band is None else (df.band == band).to_numpy()
    s = np.asarray(score)[m]
    s = s + 1e-12 * np.random.default_rng(0).random(len(s))
    o = np.argsort(-s)
    e = (df.j * df.w).to_numpy()[m][o]
    y = df.y.to_numpy()[m][o]
    c = np.cumsum(e) / e.sum()
    g = np.cumsum(y) / y.sum()
    # exposure-weighted AUC: chance a lost ship sat in a riskier-scored jump than a random jump
    auc = np.sum(y / y.sum() * (1 - (c - e / e.sum() / 2)))
    return [round(float(np.interp(f, c, g)), 3) for f in fr] + [round(float(auc), 4)]


def bands(
    p,
    df,
    edges=(0, 1 / 100000, 1 / 30000, 1 / 10000, 1 / 3000, 1 / 1000, 1 / 300, 1 / 100, 1 / 30, 1),
    nday=None,
):
    e = (df.j * df.w).to_numpy()
    y = df.y.to_numpy()
    day = (df.k // 24).to_numpy()
    rows = []
    b = np.digitize(p, edges) - 1
    for q in range(len(edges) - 1):
        m = b == q
        if e[m].sum() <= 0:
            continue
        ed = np.bincount(day[m], e[m] * p[m])
        yd = np.bincount(day[m], y[m], len(ed))
        u = np.flatnonzero(np.bincount(day)[: len(ed)] > 0)
        r = np.random.default_rng(1)
        bs = [
            (yd[q2].sum() / max(ed[q2].sum(), 1e-9))
            for q2 in (r.choice(u, len(u)) for _ in range(300))
        ]
        rows.append(
            dict(
                band=f"1 in {1 / edges[q + 1]:.0f} to {'inf' if edges[q] == 0 else round(1 / edges[q])}",
                jumps=round(e[m].sum()),
                said=f"1 in {e[m].sum() / (e[m] * p[m]).sum():.0f}",
                was=f"1 in {e[m].sum() / max(y[m].sum(), 0.5):.0f}",
                lost=int(y[m].sum()),
                expected=round((e[m] * p[m]).sum(), 1),
                ratio=round(y[m].sum() / (e[m] * p[m]).sum(), 2),
                lo=round(np.quantile(bs, 0.025), 2),
                hi=round(np.quantile(bs, 0.975), 2),
            )
        )
    return pd.DataFrame(rows)


def app_score(S):
    S = np.nan_to_num(S)
    return np.where(S >= 10, np.minimum(0.30 + 0.02 * S, 0.70), 0.0)
