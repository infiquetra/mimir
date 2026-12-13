//! Synthetic rows using Wanderer controllers at 9e36a42a (2026-12-12).
//! No captured private map, character or signature data.
use serde_json::{json, Value};

pub const MAP: &str = "aaaaaaaa-9876-4321-8123-abcdef012345";
pub const NOW: i64 = 1_797_120_060;

pub fn fixture(from: i64, to: i64) -> (Value, Value) {
    let at = "2026-12-13T00:00:00.000000Z";
    let edge = json!({"id":"bbcdef01-2345-4678-91ab-cdef01234567","solar_system_source":from,
        "solar_system_target":to,"type":0,"ship_size_type":2,"time_status":0,"mass_status":0,
        "inserted_at":at,"updated_at":at});
    let map = json!({"systems":[{"solar_system_id":from,"visible":true},{"solar_system_id":to,"visible":true}],
        "connections":[edge,edge]});
    let sig = |origin, dest, signature: &str, kind: &str| {
        json!({
            "solar_system_id":origin,"linked_system_id":dest,"eve_id":signature,
            "type":kind,"group":"Wormhole","deleted":false,"updated_at":at
        })
    };
    (
        map,
        json!({"data":[sig(from,to,"AAA-123","B274"),sig(to,from,"BBB-456","K162")]}),
    )
}
