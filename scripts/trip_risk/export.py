"""Write the small table the app bundles. export.py TABLE_END(day the table stops, exclusive) COEF.pkl"""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from glm import *
import classmix

# ASSUMED share of all gate jumps per hull (capsules make up the rest); not public, see docs. spread = factor either way
TRAFFIC = {
    "small": (0.37, 0.42, 0.38, 2.0),
    "destroyer": (0.06, 0.12, 0.09, 2.0),
    "cruiser": (0.11, 0.17, 0.24, 2.0),
    "battlecruiser": (0.05, 0.05, 0.06, 2.0),
    "battleship": (0.08, 0.04, 0.06, 2.0),
    "hauler": (0.08, 0.03, 0.015, 2.5),
    "blockade": (0.04, 0.03, 0.02, 2.5),
    "dst": (0.05, 0.02, 0.007, 2.5),
    "freighter": (0.04, 0.005, 0.001, 4.0),
    "industrial": (0.04, 0.015, 0.017, 2.5),
    "capital": (0.001, 0.01, 0.02, 3.0),
}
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
CEN = [np.log(1 / 20000), np.log(1 / 350), np.log(1 / 750)]


def fmt(x):
    return (
        (f"{x:.2f}" if x < 10 else f"{x:.1f}" if x < 100 else f"{x:.0f}").rstrip("0").rstrip(".")
        if x < 100
        else f"{x:.0f}"
    )


def coef_rows(kind, be, N):
    order = ORDER
    d = dict(zip(N, be))
    o = []
    for b in range(3):
        o.append(kind + f"|{b}|" + "|".join(f"{d.get(f'{t}|{b}', 0.0):.4f}" for t in order))
    return o


def write(path, s, end, live, off, cm, days=90, frm="", to=""):
    t = s.table(end, days)
    L = [
        "# Trip risk: chance that one ship is lost at a gate, per system and part of the day.",
        "# Fitted on public loss records (killmails) and hourly jump counts archived by EVE Ref (data.everef.net).",
        "# Method, limits and test results: docs/trip-risk.md. Built by scripts/trip_risk.",
        "# Systems: id|security (* = gateway)|ln(loss per arrival)*100 x6 four-hour parts from 00:52 EVE|usual arrivals per hour x6|usual ESI ship and pod kills|victims per 1000: light,combat,industrial,freighter",
    ]
    L.append(f"trained|{frm}|{to}")
    L.append("centre|" + "|".join(f"{c:.5f}" for c in CEN))
    L += coef_rows("live", *live) + coef_rows("offline", *off)
    for i, c in enumerate(classmix.C):
        w = cm["within"][:, i]
        L.append(
            f"hull|{c}|"
            + "|".join(f"{x:.4f}" for x in w)
            + "|"
            + "|".join(str(x) for x in TRAFFIC[c][:3])
            + f"|{TRAFFIC[c][3]}"
        )
    L.append("cargo_edges|" + "|".join(f"{x:.0f}" for x in classmix.CB[1:-1]))
    for c, v in cm["cargo"].items():
        L.append(f"cargo|{c}|" + "|".join(f"{x:.3f}" for x in v["mult"]))
    for i, sid in enumerate(s.ids):
        L.append(
            f"{sid}|{'HLN'[s.band[i]]}{'*' if (s.band[i] == 1 and s.nbh[i] >= 2) or (s.band[i] == 2 and s.nbl[i] >= 1) else ''}|"
            + "|".join(f"{100 * np.log(t['rb'][b, i]):.0f}" for b in range(6))
            + "|"
            + "|".join(fmt(t["jb"][b, i]) for b in range(6))
            + f"|{t['ks'][i]:.2f}|{t['kp'][i]:.2f}|"
            + "|".join(f"{1000 * x:.0f}" for x in cm["ps"][i])
        )
    open(path, "w").write("\n".join(L) + "\n")
    print(path, len(L), "lines", os.path.getsize(path), "bytes")


import os
