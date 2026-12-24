#!/usr/bin/env python3
"""Build ``assets/sde/dogma_engine.json`` from CCP's official Static Data Export.

Usage: generate_dogma_engine_sde.py <eve-online-static-data-BUILD-jsonl.zip> [out.json]

The zip comes from https://developers.eveonline.com/static-data. Rows are
positional arrays to keep the bundled file small; ``src/dogma/catalogue.rs``
documents and parses the same order.
"""
import json
import sys
import zipfile

CATEGORIES = {6, 7, 8, 16, 18, 20, 32, 87}
CHARACTER_TYPE = 1373
SHIP_MODES_GROUP = 1306
FUNCS = {
    "ItemModifier": 0,
    "LocationModifier": 1,
    "LocationGroupModifier": 2,
    "LocationRequiredSkillModifier": 3,
    "OwnerRequiredSkillModifier": 4,
}
DOMAINS = {"itemID": 0, "shipID": 1, "charID": 2, "otherID": 3}
# Attributes CCP keeps on the type row instead of in the dogma table.
TYPE_ROW_ATTRIBUTES = (("mass", 4), ("capacity", 38), ("volume", 161), ("radius", 162))
# The Ishkur's drone hit point trait reads "10% per level" for shield, armor
# and hull; the shield row alone is published as a flat addition.
PERCENT_NOT_FLAT = {"shipBonusDroneShieldHitpointsGF2"}
BUFF_OPERATIONS = {
    "PreAssignment": -1, "PreMul": 0, "PreDiv": 1, "ModAdd": 2, "ModSub": 3,
    "PostMul": 4, "PostDiv": 5, "PostPercent": 6, "PostAssignment": 7,
}


def number(value):
    value = float(value)
    return int(value) if value == int(value) and abs(value) < 1e15 else value


def main():
    archive = zipfile.ZipFile(sys.argv[1])
    out = sys.argv[2] if len(sys.argv) > 2 else "assets/sde/dogma_engine.json"

    def rows(name):
        with archive.open(f"{name}.jsonl") as handle:
            for line in handle:
                yield json.loads(line)

    build = next(rows("_sde"))["buildNumber"]
    groups = {g["_key"]: g["categoryID"] for g in rows("groups")}
    kept = {}
    for t in rows("types"):
        category = groups[t["groupID"]]
        # Pilots still own civilian gear and event boosters that CCP leaves
        # unpublished.
        owned = category == 20 or (t["name"]["en"].startswith("Civilian ") and category in (7, 8))
        published = category in CATEGORIES and (t.get("published") or owned)
        if published or t["_key"] == CHARACTER_TYPE or t["groupID"] == SHIP_MODES_GROUP:
            kept[t["_key"]] = (t, category)

    types, used_effects, used_attributes = [], set(), set()
    dogma = {d["_key"]: d for d in rows("typeDogma") if d["_key"] in kept}
    for type_id, (t, category) in sorted(kept.items()):
        row = dogma.get(type_id, {})
        values = {a["attributeID"]: a["value"] for a in row.get("dogmaAttributes") or []}
        for field, attribute in TYPE_ROW_ATTRIBUTES:
            if t.get(field) is not None:
                values[attribute] = t[field]
        effects = [e["effectID"] for e in row.get("dogmaEffects") or []]
        used_effects.update(effects)
        used_attributes.update(values)
        flat = [x for a, v in sorted(values.items()) for x in (a, number(v))]
        types.append([type_id, t["groupID"], category, flat, effects])

    effects = []
    for e in rows("dogmaEffects"):
        if e["_key"] not in used_effects:
            continue
        modifiers = []
        for m in e.get("modifierInfo") or []:
            func, domain = FUNCS.get(m.get("func")), DOMAINS.get(m.get("domain"))
            if func is None or domain is None:
                continue  # projected onto a target or a structure, never the own fit
            operation = 6 if e["name"] in PERCENT_NOT_FLAT else m["operation"]
            modifiers.append([func, domain, operation, m["modifiedAttributeID"],
                              m["modifyingAttributeID"], m.get("skillTypeID") or m.get("groupID") or 0])
            used_attributes.update((m["modifiedAttributeID"], m["modifyingAttributeID"]))
        chance = int("fittingUsageChanceAttributeID" in e)
        effects.append([e["_key"], e["effectCategoryID"], chance, modifiers])

    buffs = []
    for b in rows("dbuffCollections"):
        buffs.append([
            b["_key"], int(b["aggregateMode"] == "Minimum"), BUFF_OPERATIONS[b["operationName"]],
            [m["dogmaAttributeID"] for m in b.get("itemModifiers", [])],
            [m["dogmaAttributeID"] for m in b.get("locationModifiers", [])],
            [[m["dogmaAttributeID"], m["groupID"]] for m in b.get("locationGroupModifiers", [])],
            [[m["dogmaAttributeID"], m["skillID"]] for m in b.get("locationRequiredSkillModifiers", [])],
        ])

    raw_attributes = {a["_key"]: a for a in rows("dogmaAttributes")}
    for a in raw_attributes.values():
        if a["_key"] in used_attributes:
            used_attributes = used_attributes | {a.get("minAttributeID", 0), a.get("maxAttributeID", 0)}
    attributes = [[
        k, number(a.get("defaultValue") or 0), int(a["stackable"]), int(a["highIsGood"]),
        a.get("minAttributeID", 0), a.get("maxAttributeID", 0),
    ] for k, a in sorted(raw_attributes.items()) if k in used_attributes]

    document = {"build": build, "attributes": attributes, "effects": effects, "buffs": buffs, "types": types}
    with open(out, "w", encoding="utf-8") as handle:
        json.dump(document, handle, separators=(",", ":"))
        handle.write("\n")
    print(f"build {build}: {len(types)} types, {len(effects)} effects, {len(attributes)} attributes")


if __name__ == "__main__":
    main()
