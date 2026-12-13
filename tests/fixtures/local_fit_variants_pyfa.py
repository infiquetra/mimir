"""Measure the local fit fixtures with Pyfa's own fitting engine, without opening a window.

In a fresh https://github.com/pyfa-org/Pyfa checkout at v2.71.0 on Linux with the
wxPython runtime libraries available, run these commands from the Pyfa directory.

    uv sync --locked --no-default-groups --group wx-binary --python 3.12
    export TRAVIS=true PYTHONPATH="$PWD"  # In-memory saved fits
    .venv/bin/python db_update.py
    .venv/bin/python /path/to/local_fit_variants_pyfa.py > /tmp/observations.json

Only the six named skills vary. Pyfa's prerequisite enforcement is disabled for
these controls, so this measures fit statistics without asserting pilot eligibility.
The synthetic Glorified Unstable roll has no relation to any player's item.
Each absolute tolerance uses the displayed unit, including percentage points for
resistances. A millionth accommodates floating point noise below display precision.
"""

import json
import subprocess

import eos.config
import eos.db
from eos.const import FittingModuleState, ImplantLocation
from eos.saveddata.character import Character
from eos.saveddata.fit import Fit
from eos.saveddata.implant import Implant
from eos.saveddata.module import Module
from eos.saveddata.ship import Ship

if eos.config.saveddata_connectionstring != "sqlite:///:memory:":
    raise RuntimeError("Set TRAVIS=true to keep Pyfa saved fits in memory")

PARTIAL = {
    eos.db.getItem("CPU Management").ID: 4,
    eos.db.getItem("Power Grid Management").ID: 3,
    eos.db.getItem("Capacitor Management").ID: 2,
    eos.db.getItem("Navigation").ID: 3,
    eos.db.getItem("Shield Management").ID: 4,
    eos.db.getItem("Hull Upgrades").ID: 2,
}
WEB = {6: 7.5, 20: -63, 50: 27.5, 54: 11000}
WEB_ATTRS = (50, 30, 6, 20, 54, 73)
DAMAGE_TYPES = ("em", "thermal", "kinetic", "explosive")


def source_values(fields):
    return {
        item: {
            k: eos.db.getItem(item).attributes[eos.db.getAttributeInfo(k).name].value for k in keys
        }
        for item, keys in fields.items()
    }


def measure(name, skills, implant=None, online=True, web=False):
    fit = Fit(Ship(eos.db.getItem("Rifter")))
    fit.character = Character("Sample", defaultLevel=0)
    for skill, level in skills.items():
        fit.character.getSkill(skill).setLevel(level, ignoreRestrict=True)
    assert {s.itemID: s.level for s in fit.character.skills if s.level} == skills
    if implant:
        fit.implantSource = ImplantLocation.FIT
        fit.implants.append(Implant(eos.db.getItem(implant)))
    if web:
        roll = eos.db.getMutaplasmid(85558)
        module = Module(roll.resultingItem, eos.db.getItem("Stasis Webifier II"), roll)
        assert module.itemID == 47702 and set(module.mutators) == WEB.keys()
        for key, value in WEB.items():
            module.mutators[key].value = value
            assert module.mutators[key].value == value
    else:
        module = Module(eos.db.getItem("Damage Control II"))
    module.state = FittingModuleState.ONLINE if online else FittingModuleState.OFFLINE
    fit.modules.append(module)
    fit.calculateModifiedAttributes()
    ship = fit.ship.itemModifiedAttributes
    expected = {
        "cpu_output": ship["cpuOutput"],
        "cpu_used": fit.cpuUsed,
        "power_output": ship["powerOutput"],
        "power_used": fit.pgUsed,
        "capacitor_capacity": ship["capacitorCapacity"],
        "max_velocity": fit.maxSpeed,
        "shield_capacity": ship["shieldCapacity"],
        "armor_hp": ship["armorHP"],
    }
    # Convert Pyfa's damage resonance to the percentage its resistance gauges show.
    for kind in DAMAGE_TYPES:
        expected[f"shield_{kind}"] = (1 - ship[f"shield{kind.title()}DamageResonance"]) * 100
    case = {
        "name": name,
        "skills": skills,
        "implant": implant,
        "online": online,
        "expected": expected,
    }
    if web:
        case["attributes"] = {
            k: module.itemModifiedAttributes[eos.db.getAttributeInfo(k).name] for k in WEB_ATTRS
        }
    return case


assert eos.db.getItem(13237).name == "Eifyr and Co. 'Rogue' Navigation NN-603"
assert eos.db.getItem(85558).name == "Glorified Unstable Stasis Webifier Mutaplasmid"
baseline_web = measure("baseline", {}, web=True)
partial_web = measure("partial", PARTIAL, web=True)
attributes = baseline_web.pop("attributes")
pilot_attributes = partial_web.pop("attributes")
assert attributes == pilot_attributes
fixture = {
    "pyfa_version": subprocess.check_output(
        ["git", "describe", "--tags", "--exact-match"], text=True
    ).strip(),
    "pyfa_commit": subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip(),
    "client_build": int(eos.config.gamedata_version),
    "ship_type_id": eos.db.getItem("Rifter").ID,
    "module_type_id": eos.db.getItem("Damage Control II").ID,
    "absolute_tolerance": 0.000001,
    "units": {
        "cpu_output": "tf",
        "cpu_used": "tf",
        "power_output": "MW",
        "power_used": "MW",
        "capacitor_capacity": "GJ",
        "max_velocity": "m/s",
        "shield_capacity": "HP",
        "armor_hp": "HP",
        **{f"shield_{kind}": "%" for kind in DAMAGE_TYPES},
    },
    "cases": [
        measure("baseline", {}),
        measure("partial", PARTIAL),
        measure("partial_implant", PARTIAL, implant=13237),
        measure("partial_offline", PARTIAL, online=False),
    ],
    "module_units": {
        6: "GJ",
        20: "%",
        30: "MW",
        50: "tf",
        51: "ms",
        54: "m",
        64: "x",
        68: "HP",
        73: "ms",
        84: "HP",
        204: "x",
        1886: "x",
    },
    "module_attributes": source_values(
        {
            400: (68,),
            527: WEB_ATTRS,
            519: (64, 204),
            1183: (84,),
            2889: (51,),
            33076: (84, 1886),
        }
    ),
    "source_attributes": source_values(
        {
            587: (48, 11, 482, 37, 263, 265, 271, 274, 273, 272),
            2048: (50, 30, 271, 274, 273, 272),
            3426: (424,),
            3413: (313,),
            3418: (1079,),
            3449: (315,),
            3419: (337,),
            3394: (335,),
            13237: (1076,),
        }
    ),
    "rolled_web": {
        "base_type_id": 527,
        "mutaplasmid_type_id": 85558,
        "type_id": 47702,
        "overrides": WEB,
        "attributes": attributes,
        "cases": [baseline_web, partial_web],
    },
}
print(json.dumps(fixture, indent=2, allow_nan=False))
