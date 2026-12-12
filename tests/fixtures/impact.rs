use serde_json::{json, Value};
pub const FIRST: &str = "20261210T110000Z";
pub const SECOND: &str = "20261210T120000Z";

pub fn release(second: bool) -> Value {
    let mut types = vec![
        (585, "Slasher", 25),
        (2046, "Drive", 60),
        (34, "Ore", 80),
        (801, "Plate", 80),
        (802, "Frame", 80),
        (901, "Plate blueprint", 90),
        (902, "Frame blueprint", 90),
    ];
    if !second {
        types.push((587, "Rifter", 25));
    }
    let types: Vec<_> = types
        .into_iter()
        .map(|(id, name, g)| json!({"typeID":id,"groupID":g,"name":{"en":name},"published":true}))
        .collect();
    let hull = |id| {
        json!({"typeID":id,"dogmaAttributes":[
        {"attributeID":37,"value":200},{"attributeID":12,"value":1},
        {"attributeID":11,"value":100},{"attributeID":48,"value":100}],"dogmaEffects":[]})
    };
    let mut rows = vec![
        hull(585),
        json!({"typeID":2046,"dogmaAttributes":[
        {"attributeID":20,"value":25},{"attributeID":30,"value":1},{"attributeID":50,"value":1}],
        "dogmaEffects":[{"effectID":11,"isDefault":false},{"effectID":700,"isDefault":false}]}),
    ];
    if !second {
        rows.push(hull(587));
    }
    let recipe = |bp, product, ingredient, quantity| {
        json!({"blueprintTypeID":bp,"maxProductionLimit":300,
        "activities":{"manufacturing":{"time":60,"materials":[{"typeID":ingredient,"quantity":quantity}],
        "products":[{"typeID":product,"quantity":1}]}}})
    };
    let attributes: Vec<_> = [37, 12, 11, 48, 20, 30, 50]
        .into_iter()
        .map(|id| json!({"attributeID":id,"name":"Attribute"}))
        .collect();
    json!({"release":if second {SECOND}else{FIRST},"buildNumber":42,
        "tables":{"types":types,"categories":[{"categoryID":6},{"categoryID":7},{"categoryID":4},{"categoryID":9}],
            "groups":[{"groupID":25,"categoryID":6},{"groupID":60,"categoryID":7},{"groupID":80,"categoryID":4},{"groupID":90,"categoryID":9}],
            "typeDogma":rows,"dogmaAttributes":attributes,
            "dogmaEffects":[{"effectID":11,"name":"loPower"},{"effectID":700,"name":"Shared drive","modifierInfo":[
                {"func":"ItemModifier","domain":"shipID","operation":if second {6}else{2},"modifiedAttributeID":37,"modifyingAttributeID":20}]}],
            "blueprints":[recipe(901,801,34,if second {5}else{2}),recipe(902,802,801,2)]}})
}

pub fn pair() -> Value {
    let mut new = release(true);
    new["previous"] = release(false);
    new["changes"] = json!(["types", "typeDogma", "dogmaEffects", "blueprints"]);
    new
}

pub fn files() -> Vec<(String, String)> {
    vec![
        ("eft".into(), "[Slasher, Scout]\nDrive".into()),
        ("dna".into(), "585:2046;1::".into()),
        (
            "json".into(),
            r#"{"name":"Frame build","product_type_id":802,"quantity":3}"#.into(),
        ),
        ("eft".into(), "[Slasher, Control]".into()),
        ("eft".into(), "[Rifter, Patrol]".into()),
    ]
}
