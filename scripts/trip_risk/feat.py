"""Features known before slot k begins, for every system. Loaded by train.py."""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import *


class Data:
    def __init__(s, path=B + "data/grid.npz"):
        z = np.load(path)
        s.ids = z["ids"]
        s.t0 = int(z["t0"])
        s.W = z["W"]
        s.K = z["K"]
        s.J = np.nan_to_num(z["J"], nan=0.0)
        s.ok = ~np.isnan(z["J"][:, 0])
        s.Y = z["Y"]
        s.A = z["A"]
        s.n, s.m = s.J.shape
        s.nd = s.n // 24
        s.sec = np.array([sysd[int(i)][1] for i in s.ids])
        s.band = np.where(s.sec >= 0.45, 0, np.where(s.sec > 0, 1, 2))
        s.con = np.unique([sysd[int(i)][3] for i in s.ids], return_inverse=True)[1]
        s.reg = np.unique([sysd[int(i)][2] for i in s.ids], return_inverse=True)[1]
        ix = {int(i): j for j, i in enumerate(s.ids)}
        s.ix = ix
        e = [(ix[int(i)], ix[g[0]]) for i in s.ids for g in gates[int(i)] if g[0] in ix]
        import scipy.sparse as sp

        e = np.array(e)
        s.adj = sp.csr_matrix((np.ones(len(e), "f4"), (e[:, 0], e[:, 1])), shape=(s.m, s.m))
        s.deg = np.asarray(s.adj.sum(1)).ravel()
        hb = s.band[e[:, 1]]
        s.nbh = np.bincount(e[:, 0], hb == 0, s.m)
        s.nbl = np.bincount(e[:, 0], hb == 1, s.m)
        # daily sums, 6 blocks of 4 hours. Slots start at :52, day index = slot//24
        J = s.J * s.ok[:, None]
        Y = s.Y * s.ok[:, None]
        s.Jb = J.reshape(s.nd, 6, 4, s.m).sum(2)
        s.Yb = Y.reshape(s.nd, 6, 4, s.m).sum(2).astype("f4")
        s.Ab = s.A.reshape(s.nd, 6, 4, s.m).sum(2).astype("f4")
        ks = s.K[0].astype("f4")
        kp = s.K[1].astype("f4")
        good = ks[:, 0] >= 0
        ks[~good] = 0
        kp[~good] = 0
        s.cKS = np.concatenate([np.zeros((1, s.m)), ks.reshape(s.nd, 24, s.m).sum(1).cumsum(0)])
        s.cKP = np.concatenate([np.zeros((1, s.m)), kp.reshape(s.nd, 24, s.m).sum(1).cumsum(0)])
        s.cKn = np.concatenate([[0], good.reshape(s.nd, 24).sum(1).cumsum()])
        s.cJ = np.concatenate([np.zeros((1, 6, s.m)), s.Jb.cumsum(0)])
        s.cY = np.concatenate([np.zeros((1, 6, s.m)), s.Yb.cumsum(0)])
        s.cA = np.concatenate([np.zeros((1, 6, s.m)), s.Ab.cumsum(0)])

    def shrink(s, y, j):
        """empirical-Bayes rate per jump: band -> region -> constellation -> system; strengths are in expected losses"""

        # strengths tuned on May 2026 predicting June 2026, per band (high, low, null)
        def lvl(g, n, prior, a):
            a = np.array(a, float)[s.band]
            yy = np.bincount(g, y, n)[g]
            ee = np.bincount(g, j * prior, n)[g]
            return prior * (yy + a) / (ee + a)

        r = np.bincount(s.band, y, 3) / np.maximum(np.bincount(s.band, j, 3), 1)
        r = r[s.band]
        rb = s.reg * 3 + s.band
        r = lvl(rb, rb.max() + 1, r, (10, 10, 10))
        cb = s.con * 3 + s.band
        r = lvl(cb, cb.max() + 1, r, (2, 8, 5))
        return lvl(np.arange(s.m), s.m, r, (1, 4, 4))

    def table(s, end, days):
        """frozen table from `days` days ending before day index `end`: system rate, block rates, mean jumps per hour and block"""
        a = max(0, end - days)
        j = s.cJ[end] - s.cJ[a]
        y = s.cY[end] - s.cY[a]
        al = s.cA[end] - s.cA[a]
        nd = end - a
        r = s.shrink(y.sum(0), j.sum(0))
        bb = np.stack(
            [
                np.bincount(s.band, y[b], 3) / np.maximum(np.bincount(s.band, j[b], 3), 1)
                for b in range(6)
            ]
        )
        bm = np.bincount(s.band, y.sum(0), 3) / np.bincount(s.band, j.sum(0), 3)
        prof = (bb / bm)[:, s.band]
        e = j * r * prof
        ab = np.array([8.0, 20.0, 25.0])[s.band]
        rb = r * prof * (y + ab) / (e + ab)
        nk = max(1, s.cKn[end] - s.cKn[a])
        return dict(
            r=r,
            rb=rb,
            jb=j / (nd * 4),
            all=al.sum(0) / nd,
            ks=(s.cKS[end] - s.cKS[a]) / nk,
            kp=(s.cKP[end] - s.cKP[a]) / nk,
        )


NAMES = [
    "ks",
    "kp",
    "lr",
    "lrb",
    "rel7",
    "all90",
    "ljb",
    "band",
    "sec",
    "deg",
    "nbh",
    "nbl",
    "hod",
    "dow",
    "S",
    "P",
    "N",
    "W",
    "kpj",
    "wrel",
    "nbS",
    "nbP",
    "A1",
    "A2",
    "A3_6",
    "Y1",
    "Y2",
    "Y3_6",
    "Y24",
    "nbA1",
    "nbY1",
    "since",
]
OFFLINE = [
    "ks",
    "kp",
    "lr",
    "lrb",
    "all90",
    "ljb",
    "band",
    "sec",
    "deg",
    "nbh",
    "nbl",
    "hod",
    "dow",
]
SNAP = ["S", "P", "N", "W", "kpj", "wrel", "nbS", "nbP"]
DAILY = ["rel7", "Y24"]
FEED = ["A1", "A2", "A3_6", "Y1", "Y2", "Y3_6", "nbA1", "nbY1", "since"]


def features(s, k, tab, tab7=None, feed=True):
    """all systems for slot k -> dict of arrays"""
    f = {}
    h = k % 24
    b = h // 4
    day = k // 24
    f["lr"] = np.log(tab["r"])
    f["lrb"] = np.log(tab["rb"][b])
    f["rel7"] = np.log(tab7["r"] / tab["r"]) if tab7 else np.zeros(s.m)
    f["ks"] = tab["ks"]
    f["kp"] = tab["kp"]
    f["all90"] = tab["all"]
    f["ljb"] = np.log(tab["jb"][b] + 0.1)
    f["band"] = s.band
    f["sec"] = s.sec
    f["deg"] = s.deg
    f["nbh"] = s.nbh
    f["nbl"] = s.nbl
    f["hod"] = np.full(s.m, h)
    f["dow"] = np.full(s.m, ((s.t0 // 24) + day + 3) % 7)
    c = k
    while c > k - 3 and c > 0 and s.K[0, c, 0] < 0:
        c -= 1
    nan = np.full(s.m, np.nan)
    if s.K[0, c, 0] >= 0:
        S, P, N = s.K[:, c].astype("f4")
    else:
        S = P = N = nan
    c = k
    while c > k - 3 and c > 0 and s.W[c, 0] < 0:
        c -= 1
    W = s.W[c].astype("f4") if s.W[c, 0] >= 0 else nan
    f.update(
        S=S,
        P=P,
        N=N,
        W=W,
        kpj=S / (W + 5),
        wrel=np.log((W + 1) / (2 * tab["jb"][b] + 1)),
        nbS=s.adj @ np.nan_to_num(S),
        nbP=s.adj @ np.nan_to_num(P),
    )
    if feed:
        A = s.A
        Y = s.Y
        f["A1"] = A[k - 1]
        f["A2"] = A[k - 2]
        f["A3_6"] = A[k - 6 : k - 2].sum(0)
        f["Y1"] = Y[k - 1]
        f["Y2"] = Y[k - 2]
        f["Y3_6"] = Y[k - 6 : k - 2].sum(0)
        f["Y24"] = Y[k - 24 : k - 6].sum(0)
        f["nbA1"] = s.adj @ A[k - 1].astype("f4")
        f["nbY1"] = s.adj @ Y[k - 1].astype("f4")
        z = np.full(s.m, 48.0)
        w = Y[max(0, k - 24) : k][::-1]
        hit = w.any(0)
        z[hit] = w.argmax(0)[hit]
        f["since"] = z
    return f
