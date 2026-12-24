"""Fit formula + table. build_table.py ROW0 ROW1 LAG TABLE_END OUT.psv  (table = 90 days before TABLE_END, exclusive)"""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from export import *

a, b, lag, end, out = sys.argv[1:6]
s = Data()
lag = eval(lag)
tr = sample(s, dayidx(s, a), dayidx(s, b) + 1, lag=lag)
print("rows", len(tr), "losses", tr.y.sum())
L = fit_glm(tr)
O = fit_glm(tr, live=False)
for t in ORDER:
    print(t, [round(dict(zip(*L[::-1]))[f"{t}|{q}"], 2) for q in range(3)], end="; ")
e = dayidx(s, end)
d = pd.read_pickle(B + "data/losses.pkl")
cm = classmix.fit(d[d.t < (s.t0 + e * 24) * 3600], s.ids, 25.0)
print()
f = lambda i: str(D.date.fromordinal(D.date(1970, 1, 1).toordinal() + s.t0 // 24 + i))
write(out, s, e, L, O, cm, frm=f(max(0, e - 90)), to=f(e - 1))
pickle.dump((L, O), open(B + "data/coef.pkl", "wb"))
