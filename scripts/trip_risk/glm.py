"""Compact formula: log rate = log table rate + band-specific linear terms in a few hourly signals. Poisson, IRLS with ridge."""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from train import *


def terms(df, live=True):
    b = df.band.to_numpy().astype(int)
    T = []
    N = []

    def add(n, x):
        for q in range(3):
            T.append(np.where(b == q, x, 0.0))
            N.append(f"{n}|{q}")

    add("one", 1.0)
    m = {0: np.log(1 / 20000), 1: np.log(1 / 350), 2: np.log(1 / 750)}
    c = np.array([m[q] for q in b])
    add("rate", np.clip(df.lrb - c, -6, 6))
    add("jumps", df.ljb.to_numpy() - 3)
    # gateway: low security with 2+ high neighbours, or null security next to low; camps gather there
    gw = np.where(b == 1, df.nbh.to_numpy() >= 2, (b == 2) & (df.nbl.to_numpy() >= 1)).astype(float)
    x = np.clip(df.lrb.to_numpy() - c, -6, 6)
    add("gateway", gw)
    add("gaterate", gw * x)
    if live:
        S = df.S.to_numpy()
        ok = ~np.isnan(S)
        S = np.nan_to_num(S)
        Pp = np.nan_to_num(df.P.to_numpy())
        W = np.nan_to_num(df.W.to_numpy())
        okw = ~np.isnan(df.W.to_numpy())
        add("ships", np.where(ok, np.log((S + 1) / (df.ks + 1)), 0))
        add("pods", np.where(ok, np.log((Pp + 1) / (df.kp + 1)), 0))
        add("traffic", np.where(okw, np.clip(df.wrel, -3, 3), 0))
        add("quiet", (ok & (S == 0) & (Pp == 0)).astype(float))
        add("surprise", np.where(ok, np.log((S + 1) / (df.ks + 1)), 0) * x)
        add("podshare", np.where(ok, Pp / (S + 1), 0).clip(0, 2))
    return np.stack(T, 1), N


def fit_glm(df, live=True, ridge=5.0, it=25):
    X, N = terms(df, live)
    y = df.y.to_numpy(float)
    w = df.w.to_numpy(float)
    off = (np.log(df.j) + df.lrb).to_numpy(float)
    be = np.zeros(X.shape[1])
    for _ in range(it):
        mu = np.exp(np.clip(X @ be + off, -30, 8))
        g = X.T @ (w * (y - mu)) - ridge * be
        H = (X * (w * mu)[:, None]).T @ X + ridge * np.eye(len(be))
        st = np.linalg.solve(H, g)
        st = np.clip(st, -1, 1)
        be += st
        if abs(st).max() < 1e-6:
            break
    return be, N


def rate_glm(be, df, live=True):
    return np.exp(np.clip(terms(df, live)[0] @ be, -6, 6) + df.lrb.to_numpy())
