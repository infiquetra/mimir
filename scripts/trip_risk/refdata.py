"""Build small lookup tables (types, prices, gates, systems) from public static data."""

import os
import orjson, numpy as np, pickle, bz2, csv, io, sys, collections

B = os.path.join(os.environ.get("TRIP_RISK_DATA", "trip-risk-data"), "")
S = B + "dl/sde/"


def rows(f):
    with open(S + f, "rb") as h:
        for l in h:
            yield orjson.loads(l)


groups = {r["_key"]: (r["categoryID"], r["name"]["en"]) for r in rows("groups.jsonl")}
tg = {}
tn = {}
vol = {}
for r in rows("types.jsonl"):
    tg[r["_key"]] = r["groupID"]
    if groups[r["groupID"]][0] == 6:
        tn[r["_key"]] = r["name"]["en"]
price = {}
other = collections.defaultdict(list)
with bz2.open(B + "dl/market-history-2026-06-10.csv.bz2", "rt") as h:
    for r in csv.DictReader(h):
        t = int(r["type_id"])
        reg = int(r["region_id"])
        if reg in (10000002, 19000001):
            price[t] = float(r["average"])
        else:
            other[t].append(float(r["average"]))
for t, v in other.items():
    price.setdefault(t, float(np.median(v)))
gates = collections.defaultdict(list)
for r in rows("mapStargates.jsonl"):
    p = r["position"]
    gates[r["solarSystemID"]].append((r["destination"]["solarSystemID"], p["x"], p["y"], p["z"]))
st = collections.defaultdict(list)
for r in rows("npcStations.jsonl"):
    p = r["position"]
    st[r["solarSystemID"]].append((r["_key"], p["x"], p["y"], p["z"]))
sysd = {
    r["_key"]: (r["name"]["en"], r["securityStatus"], r["regionID"], r["constellationID"])
    for r in rows("mapSolarSystems.jsonl")
}
pickle.dump(
    dict(groups=groups, tg=tg, tn=tn, price=price, gates=dict(gates), st=dict(st), sys=sysd),
    open(B + "data/ref.pkl", "wb"),
)
print(len(tg), len(tn), len(price), len(gates), len(sysd))
c = collections.Counter(tg[t] for t in tn)
for g, n in sorted(c.items()):
    print(g, groups[g][1], n, end="; ")
