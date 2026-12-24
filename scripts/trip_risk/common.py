import os
import numpy as np, glob, pickle, pandas as pd

B = os.path.join(os.environ.get("TRIP_RISK_DATA", "trip-risk-data"), "")
R = pickle.load(open(B + "data/ref.pkl", "rb"))
sysd = R["sys"]
G = R["groups"]
gates = R["gates"]
TN = R["tn"]
TG = R["tg"]
CLASS = {}


def _c(n, *g):
    for x in g:
        CLASS[x] = n


_c("pod", 29)
_c(
    "small", 25, 324, 830, 831, 834, 893, 1283, 1527, 31, 237, 1022, 2001, 5087, 4902
)  # frigate-sized, shuttles, corvettes
_c("destroyer", 420, 541, 1305, 1534)
_c("cruiser", 26, 358, 832, 833, 894, 906, 963, 1972)
_c("battlecruiser", 419, 540, 1201)
_c("battleship", 27, 898, 900, 381)
_c("hauler", 28)
_c("blockade", 1202)
_c("dst", 380)
_c("freighter", 513, 902)
_c("industrial", 463, 543, 941)
_c("capital", 30, 485, 547, 659, 1538, 883, 4594, 5120)
CL = [
    "small",
    "destroyer",
    "cruiser",
    "battlecruiser",
    "battleship",
    "hauler",
    "blockade",
    "dst",
    "freighter",
    "industrial",
    "capital",
    "pod",
]


def load(files):
    d = pd.DataFrame(np.concatenate([np.load(f) for f in files]))
    d = d[~d.id.duplicated()].copy()
    s = d.sys.to_numpy()
    d["sec"] = [sysd[x][1] if x in sysd else -1.0 for x in s]
    d["band"] = np.where(
        (s >= 31000000) | (s < 30000000),
        "wh",
        np.where(d.sec >= 0.45, "high", np.where(d.sec > 0, "low", "null")),
    )
    d["cls"] = d.grp.map(CLASS)
    d["val"] = d.hull + d.fit + d.cargo
    return classify(d)


def classify(d):
    """travel = a loss an ordinary traveller could have suffered; otherwise the first reason that rules it out."""
    lim = np.where(d.band == "null", 500, 250)
    side = np.where(d.ally > 0, d.ally, d.corp)
    aside = np.where(d.aally > 0, d.aally, d.acorp)
    # two-way fight: the victim's side also killed someone of the attackers' side here within 10 minutes
    slot = d.t // 600
    keys = {}
    kill = set()
    for k in (-1, 0, 1):
        kill |= set(zip(d.sys, slot + k, aside, side))
    two = np.array([(a, b, c, e) in kill for a, b, c, e in zip(d.sys, slot, side, aside)])
    # massed fight: many losses of one side in one system and 10 minutes
    mass = (
        d.groupby([d.sys, slot, pd.Series(side, index=d.index)])["id"].transform("size").to_numpy()
    )
    r = np.full(len(d), "travel", object)

    def rule(m, n):
        r[(r == "travel") & np.asarray(m)] = n

    rule(d.band == "wh", "no gate space")
    rule(d.npl == 0, "npc only")
    rule(d.concord, "criminal killed by police")
    rule(~(d.gate_km.to_numpy() < lim), "away from gate")
    rule(d.cls == "pod", "pod")
    rule((d.band == "high") & d.war, "war in high")
    rule((d.band == "high") & (d.vfac > 0) & d.afac, "militia in high")
    rule((d.corp == d.acorp) & (d.corp > 0), "own corp")
    rule(d.fought, "fought back")
    civil = d.cls.isin(["hauler", "blockade", "dst", "freighter", "industrial"]) | d.grp.isin(
        [31, 237]
    )
    rule(two & ~civil, "two-way fight")
    rule(mass >= 8, "massed fight")
    # high security: a combat hull shot by someone with clean standing and no police answer was a legal target
    # (an outlaw ganker or a flagged ship), which an ordinary traveller is not
    hi = (d.band == "high").to_numpy()
    pol = d[hi & d.concord.to_numpy()]
    K = set()
    for a, b, c in zip(pol.sys, pol.t // 600, pol.corp):
        for k in (-1, 0, 1):
            K.add((a, b + k, c))
    h = np.flatnonzero(hi & (r == "travel"))
    sysv = d.sys.to_numpy()
    ac = d.acorp.to_numpy()
    sl = np.asarray(slot)
    ans = np.zeros(len(d), bool)
    ans[h] = [(sysv[j], sl[j], ac[j]) in K for j in h]
    d["police"] = ans
    rule(hi & ~civil & ~ans & (d.minsec >= -0.01), "legal target in high")
    d["why"] = r
    return d


def show(x):
    n = lambda g: G[g][1]
    for _, k in x.iterrows():
        nm = sysd[k.sys]
        print(
            f"{k.band:4} {nm[0]:12.12} {nm[1]:4.1f} gate->{sysd.get(k.gate_to, ('-',))[0]:11.11} {k.gate_km:8.0f}km | lost {TN.get(k.ship, '?'):20.20} val {k['val'] / 1e6:7.0f}M cargo {k.cargo / 1e6:6.0f}M | by {k.npl:3d} {TN.get(k.ahull, '?')[:16]:16} smart{int(k.smart)} dic{int(k.dictor)} sec{k.minsec:5.1f} | {k.why}"
        )
