"""Run in the same Pyfa checkout and environment as local_fit_variants_pyfa.py.

    .venv/bin/python /path/to/local_fit_variants_pyfa_charge.py > /tmp/charge.json

Measure a single online 200mm AutoCannon II with and without EMP S. Pyfa stores
the weapon's optimal range as maxRange and its cycle time in milliseconds as speed.
"""

import json
import subprocess

import eos.config
import eos.db
from eos.const import FittingModuleState
from eos.saveddata.character import Character
from eos.saveddata.fit import Fit
from eos.saveddata.module import Module
from eos.saveddata.ship import Ship

if eos.config.saveddata_connectionstring != "sqlite:///:memory:":
    raise RuntimeError("Set TRAVIS=true to keep Pyfa saved fits in memory")

HULL = eos.db.getItem("Rifter")
GUN = eos.db.getItem("200mm AutoCannon II")
CHARGE = eos.db.getItem("EMP S")
PARTIAL = {3426: 4, 3413: 3, 3418: 2, 3449: 3, 3419: 4, 3394: 2}


def measure(name, skills, loaded):
    fit = Fit(Ship(HULL))
    fit.character = Character("Sample", defaultLevel=0)
    for key, level in skills.items():
        fit.character.getSkill(key).setLevel(level, ignoreRestrict=True)
    assert {s.itemID: s.level for s in fit.character.skills if s.level} == skills
    gun = Module(GUN)
    gun.state = FittingModuleState.ONLINE
    if loaded:
        gun.charge = CHARGE
    fit.modules.append(gun)
    fit.calculateModifiedAttributes()
    assert (gun.numCharges > 0) == loaded
    return {
        "name": name + ("_loaded" if loaded else "_empty"),
        "skills": skills,
        "loaded": loaded,
        "expected": {
            "cpu_used": fit.cpuUsed,
            "power_used": fit.pgUsed,
            "optimal_range": gun.itemModifiedAttributes["maxRange"],
            "cycle_time": gun.itemModifiedAttributes["speed"],
        },
    }


fixture = {
    "pyfa_version": subprocess.check_output(
        ["git", "describe", "--tags", "--exact-match"], text=True
    ).strip(),
    "pyfa_commit": subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip(),
    "client_build": int(eos.config.gamedata_version),
    "ship_type_id": HULL.ID,
    "module_type_id": GUN.ID,
    "charge_type_id": CHARGE.ID,
    "module_attributes": {
        k: GUN.attributes[eos.db.getAttributeInfo(k).name].value for k in (50, 30, 54, 51)
    },
    "charge_attributes": {120: CHARGE.attributes[eos.db.getAttributeInfo(120).name].value},
    "module_units": {50: "tf", 30: "MW", 54: "m", 51: "ms"},
    "charge_units": {120: "x"},
    "absolute_tolerance": 0.000001,
    "units": {"cpu_used": "tf", "power_used": "MW", "optimal_range": "m", "cycle_time": "ms"},
    "cases": [
        measure(name, skills, loaded)
        for name, skills in (("baseline", {}), ("partial", PARTIAL))
        for loaded in (False, True)
    ],
}
print(json.dumps(fixture, indent=2, allow_nan=False))
