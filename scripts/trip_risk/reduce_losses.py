"""Stream daily loss archives from EVE Ref and keep one short row per ship loss.
Usage: reduce_losses.py START END   (dates, inclusive; walks backwards from END)
Nothing dated TRIP_RISK_SEAL (default 2026-10-01) or later is requested."""

import os
import sys, bz2, datetime as dt, pickle, os, time, math, collections
import numpy as np, orjson, requests

B = os.path.join(os.environ.get("TRIP_RISK_DATA", "trip-risk-data"), "")
SEAL = dt.date.fromisoformat(os.environ.get("TRIP_RISK_SEAL", "2026-10-01"))
R = pickle.load(open(B + "data/ref.pkl", "rb"))
tg, price, gates, st, groups = R["tg"], R["price"], R["gates"], R["st"], R["groups"]
ship_cat = {t for t, g in tg.items() if groups[g][0] == 6}
CARGO = {5, 90, 155, 151, 176, 177, 179} | set(range(133, 150)) | set(range(181, 186))
smart = 72
DT = np.dtype(
    [
        ("id", "i8"),
        ("t", "i8"),
        ("sys", "i4"),
        ("ship", "i4"),
        ("grp", "i2"),
        ("char", "i8"),
        ("corp", "i8"),
        ("ally", "i8"),
        ("vfac", "i4"),
        ("hull", "f4"),
        ("fit", "f4"),
        ("cargo", "f4"),
        ("gate_to", "i4"),
        ("gate_km", "f4"),
        ("st_km", "f4"),
        ("natt", "i2"),
        ("npl", "i2"),
        ("concord", "?"),
        ("war", "?"),
        ("afac", "?"),
        ("smart", "?"),
        ("dictor", "?"),
        ("minsec", "f4"),
        ("acorp", "i8"),
        ("aally", "i8"),
        ("ahull", "i4"),
        ("agrp", "i2"),
        ("fought", "?"),
        ("nfit", "i2"),
    ]
)


def val(items):
    c = f = 0.0
    n = 0
    for it in items:
        q = it.get("quantity_destroyed", 0) + it.get("quantity_dropped", 0)
        p = 0.0 if it.get("singleton") == 2 else price.get(it["item_type_id"], 0.0) * q
        for s in it.get("items", ()):
            if s.get("singleton") != 2:
                p += price.get(s["item_type_id"], 0.0) * (
                    s.get("quantity_destroyed", 0) + s.get("quantity_dropped", 0)
                )
        if it.get("flag") in CARGO:
            c += p
        else:
            f += p
            n += 1
    return f, c, n


def near(lst, p):
    best = (0, float("inf"))
    for r in lst:
        d = math.dist(r[1:4], p)
        if d < best[1]:
            best = (r[0], d)
    return best


def day(sess, d):
    assert d < SEAL
    u = f"https://data.everef.net/killmails/{d.year}/killmails-{d}.tar.bz2"
    for k in range(5):
        try:
            r = sess.get(u, timeout=60)
            r.raise_for_status()
            break
        except Exception as e:
            print("retry", d, type(e).__name__, flush=True)
            time.sleep(5 * (k + 1))
    else:
        return None
    kms = []
    raw = bz2.decompress(r.content)
    seen = set()
    pos = 0
    while pos + 512 <= len(raw):
        h = raw[pos : pos + 512]
        if h[0] == 0:
            pos += 512
            continue
        size = int(h[124:136].split(b"\0")[0].strip() or b"0", 8)
        body = pos + 512
        pos = body + (size + 511) // 512 * 512
        if h[156:157] not in (b"0", b"\0") or size < 50:
            continue
        try:
            k = orjson.loads(raw[body : body + size])
        except Exception:
            continue
        if "killmail_id" not in k or k["killmail_id"] in seen:
            continue
        seen.add(k["killmail_id"])
        kms.append(k)
    att = collections.defaultdict(list)
    out = []
    nall = len(kms)
    for k in kms:
        k["_t"] = int(
            dt.datetime.fromisoformat(k["killmail_time"].replace("Z", "+00:00")).timestamp()
        )
        for a in k["attackers"]:
            if "character_id" in a:
                att[(k["solar_system_id"], a["character_id"])].append(k["_t"])
    for k in kms:
        v = k["victim"]
        s = v.get("ship_type_id", 0)
        if s not in ship_cat:
            continue
        t = k["_t"]
        sy = k["solar_system_id"]
        A = k["attackers"]
        p = v.get("position")
        g = (0, float("inf"))
        sd = (0, float("inf"))
        if p:
            q = (p["x"], p["y"], p["z"])
            g = near(gates.get(sy, ()), q)
            sd = near(st.get(sy, ()), q)
        f, c, n = val(v.get("items", ()))
        pl = [a for a in A if "character_id" in a]
        fb = next((a for a in A if a.get("final_blow")), A[0] if A else {})
        cc = collections.Counter(a.get("corporation_id", 0) for a in pl).most_common(1)
        ca = collections.Counter(a.get("alliance_id", 0) for a in pl).most_common(1)
        ch = collections.Counter(a.get("ship_type_id", 0) for a in pl).most_common(1)
        ch = ch[0][0] if ch else 0
        vc = v.get("character_id", 0)
        fo = any(abs(x - t) <= 1200 for x in att.get((sy, vc), ())) if vc else False
        out.append(
            (
                k["killmail_id"],
                t,
                sy,
                s,
                tg[s],
                vc,
                v.get("corporation_id", 0),
                v.get("alliance_id", 0),
                v.get("faction_id", 0),
                price.get(s, 0.0),
                f,
                c,
                g[0],
                min(g[1] / 1e3, 3e9),
                min(sd[1] / 1e3, 3e9),
                min(len(A), 30000),
                min(len(pl), 30000),
                any(a.get("corporation_id") == 1000125 for a in A),
                "war_id" in k,
                any("faction_id" in a for a in pl),
                any(tg.get(a.get("weapon_type_id", 0)) == smart for a in pl),
                any(tg.get(a.get("ship_type_id", 0)) in (541, 894) for a in pl),
                min((a.get("security_status", 0) for a in pl), default=0.0),
                cc[0][0] if cc else 0,
                ca[0][0] if ca else 0,
                ch,
                tg.get(ch, 0),
                fo,
                n,
            )
        )
    return np.array(out, dtype=DT), nall, len(r.content)


if __name__ == "__main__":
    a, b = map(dt.date.fromisoformat, sys.argv[1:3])
    assert b < SEAL
    s = requests.Session()
    d = b
    t0 = time.time()
    n = 0
    while d >= a:
        fn = f"{B}data/km/{d}.npy"
        if not os.path.exists(fn):
            r = day(s, d)
            if r is None:
                print("FAILED", d, flush=True)
            else:
                np.save(fn, r[0])
                n += 1
                print(
                    d,
                    "all",
                    r[1],
                    "ships",
                    len(r[0]),
                    "bytes",
                    r[2],
                    f"{(time.time() - t0) / n:.1f}s/day",
                    flush=True,
                )
        d -= dt.timedelta(1)
