"""Who gets killed, given a travel loss: class group by system, class within band, cargo selection in high security.
classmix.py TRAIN_END TEST0 TEST1 -> writes data/classmix.pkl"""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import *
import datetime as D

GR = {
    "small": 0,
    "destroyer": 0,
    "cruiser": 1,
    "battlecruiser": 1,
    "battleship": 1,
    "capital": 1,
    "hauler": 2,
    "blockade": 2,
    "dst": 2,
    "industrial": 2,
    "freighter": 3,
}
C = [c for c in CL if c != "pod"]
BN = ["high", "low", "null"]
CB = [0, 1e6, 1e7, 1e8, 3e8, 1e9, 2e9, 5e9, 1e14]


def ts(x):
    return D.datetime.fromisoformat(x + "T00:00:00+00:00").timestamp()


def pav(y, w):
    y = list(map(float, y))
    w = list(map(float, w))
    b = [[a, c, 1] for a, c in zip(y, w)]
    i = 0
    while i < len(b) - 1:
        if b[i][0] > b[i + 1][0] + 1e-15:
            a, c, n = b[i]
            a2, c2, n2 = b[i + 1]
            b[i] = [(a * c + a2 * c2) / (c + c2), c + c2, n + n2]
            del b[i + 1]
            i = max(0, i - 1)
        else:
            i += 1
    return np.concatenate([[a] * n for a, _, n in b])


def fit(d, ids, a=12.0):
    t = d[d.why == "travel"]
    g = t.cls.map(GR).to_numpy()
    si = t.si.to_numpy()
    m = len(ids)
    cnt = np.zeros((m, 4))
    np.add.at(cnt, (si, g), 1)
    sec = np.array([sysd[int(i)][1] for i in ids])
    band = np.where(sec >= 0.45, 0, np.where(sec > 0, 1, 2))
    con = np.unique([sysd[int(i)][3] for i in ids], return_inverse=True)[1] * 3 + band
    pb = np.stack([cnt[band == b].sum(0) for b in range(3)]) + 1.0
    pb /= pb.sum(1, keepdims=True)
    cc = np.zeros((con.max() + 1, 4))
    np.add.at(cc, con, cnt)
    pc = (cc[con] + a * pb[band]) / (cc[con].sum(1, keepdims=True) + a)
    ps = (cnt + a * pc) / (cnt.sum(1, keepdims=True) + a)
    within = np.zeros((3, len(C)))
    for b in range(3):
        n = t[t.band == BN[b]].cls.value_counts().reindex(C).fillna(0).to_numpy() + 0.5
        for q in range(4):
            u = np.array([GR[c] == q for c in C])
            within[b, u] = n[u] / n[u].sum()
    # cargo selection, high security only: gank share / share among ships killed regardless of cargo
    car = {}
    ctl = d[
        (d.gate_km < 250)
        & (
            ((d.band == "high") & (d.why == "war in high"))
            | ((d.band == "low") & (d.why == "travel"))
        )
    ]
    gk = t[t.band == "high"]
    for c in ("hauler", "blockade", "dst", "freighter", "industrial"):
        x = np.histogram(gk[gk.cls == c].cargo, CB)[0]
        wa = ctl[(ctl.cls == c) & (ctl.band == "high")].cargo
        lo = ctl[(ctl.cls == c) & (ctl.band == "low")].cargo
        w = np.histogram(wa, CB)[0]
        l = np.histogram(lo, CB)[0]
        z = (w + 1) / (w + 1).sum() * 0.5 + (l + 1) / (l + 1).sum() * 0.5
        r = (x + 1) / (x + 1).sum() / z
        car[c] = dict(mult=pav(r, z), raw=r, n=x, ctl=z)
    return dict(ids=ids, ps=ps, pb=pb, within=within, cargo=car, band=band, cnt=cnt)


if __name__ == "__main__":
    d = pd.read_pickle(B + "data/losses.pkl")
    ids = np.load(B + "data/grid.npz")["ids"]
    a, b, c = map(ts, sys.argv[1:4])
    tr = d[d.t < a]
    te = d[(d.t >= b) & (d.t < c + 86400) & (d.why == "travel")]
    for al in (3, 6, 12, 25, 50):
        m = fit(tr, ids, al)
        g = te.cls.map(GR).to_numpy()
        si = te.si.to_numpy()
        bd = m["band"][si]
        print(
            "pseudo",
            al,
            "log loss band mix",
            round(-np.log(m["pb"][bd, g]).mean(), 4),
            "system mix",
            round(-np.log(m["ps"][si, g]).mean(), 4),
            "high only",
            round(-np.log(m["pb"][bd, g])[bd == 0].mean(), 4),
            round(-np.log(m["ps"][si, g])[bd == 0].mean(), 4),
        )
    m = fit(tr, ids)
    for c in m["cargo"]:
        print(
            c,
            "raw",
            m["cargo"][c]["raw"].round(2),
            "smooth",
            m["cargo"][c]["mult"].round(2),
            "n",
            m["cargo"][c]["n"],
        )
    print(pd.DataFrame(m["within"], columns=C, index=BN).round(3).to_string())
    print(m["pb"].round(3))
    pickle.dump(m, open(B + "data/classmix.pkl", "wb"))
