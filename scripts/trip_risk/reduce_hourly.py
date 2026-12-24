"""Hourly jumps and kills per system (ESI snapshots kept by EVE Ref).
Daily 2026 files, one request at a time. Output per day: npz with snapshot unix times and
int32 arrays [snap, system index] for jumps, ship kills, pod kills, npc kills. -1 = snapshot missing.
Nothing dated TRIP_RISK_SEAL (default 2026-10-01) or later is requested."""

import os
import sys, re, bz2, datetime as dt, pickle, os, time
import numpy as np, orjson, requests

B = os.path.join(os.environ.get("TRIP_RISK_DATA", "trip-risk-data"), "")
SEAL = dt.date.fromisoformat(os.environ.get("TRIP_RISK_SEAL", "2026-10-01"))
R = pickle.load(open(B + "data/ref.pkl", "rb"))
ids = np.array(sorted(R["sys"]))
ix = {int(s): i for i, s in enumerate(ids)}
np.save(B + "data/sysids.npy", ids)
s = requests.Session()


def get(u):
    for k in range(5):
        try:
            r = s.get(u, timeout=60)
            if r.status_code == 404:
                return None
            r.raise_for_status()
            return r.content
        except Exception as e:
            print("retry", u[-50:], type(e).__name__, flush=True)
            time.sleep(4 * (k + 1))


a, b = map(dt.date.fromisoformat, sys.argv[1:3])
assert b < SEAL
d = b
while d >= a:
    fn = f"{B}data/hr/{d}.npz"
    if not os.path.exists(fn):
        t0 = time.time()
        res = {}
        for kind in ("jumps", "kills"):
            base = f"https://data.everef.net/system-{kind}/history/{d.year}/{d}/"
            html = (get(base) or b"").decode()
            names = sorted(set(re.findall(rf"system-{kind}-{d}_\d\d-\d\d-\d\d\.json\.bz2", html)))
            for qn, n in enumerate(names):
                if d < dt.date(2026, 4, 12) and qn % (6 if kind == "kills" else 2):
                    continue
                c = get(base + n)
                if not c:
                    continue
                t = int(
                    dt.datetime.strptime(
                        re.search(r"\d{4}-\d\d-\d\d_\d\d-\d\d-\d\d", n)[0], "%Y-%m-%d_%H-%M-%S"
                    )
                    .replace(tzinfo=dt.timezone.utc)
                    .timestamp()
                )
                try:
                    rows = orjson.loads(bz2.decompress(c))
                except Exception as e:
                    print("bad", n)
                    continue
                if kind == "jumps":
                    v = np.zeros(len(ids), "i4")
                    for r in rows:
                        i = ix.get(r["system_id"])
                        if i is not None:
                            v[i] = r["ship_jumps"]
                else:
                    v = np.zeros((3, len(ids)), "i4")
                    for r in rows:
                        i = ix.get(r["system_id"])
                        if i is not None:
                            v[:, i] = (r["ship_kills"], r["pod_kills"], r["npc_kills"])
                res[(kind, t)] = v
        jt = sorted(t for k, t in res if k == "jumps")
        kt = sorted(t for k, t in res if k == "kills")
        np.savez_compressed(
            fn,
            jt=np.array(jt),
            kt=np.array(kt),
            jumps=np.array([res["jumps", t] for t in jt]),
            kills=np.array([res["kills", t] for t in kt]),
        )
        print(d, len(jt), len(kt), f"{time.time() - t0:.1f}s", flush=True)
    d -= dt.timedelta(1)
