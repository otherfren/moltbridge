use molt_bridge::bridge::*;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn vectors() -> Value {
    serde_json::from_str(include_str!("bridge_vectors_v1.json")).expect("bridge vectors")
}

fn string(v: &Value) -> &str {
    v.as_str().expect("string")
}

fn seed(v: &Value) -> [u8; 32] {
    let hex = string(v);
    assert_eq!(hex.len(), 64);
    std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex"))
}

fn check(record: impl Signed + Serialize, vector: &Value, rid: &str, key: &MachineKey) {
    assert_eq!(serde_json::to_value(&record).expect("write"), vector["record"]);
    let bytes = record.signed_bytes(rid).expect("signed bytes");
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, vector["bytes"]);
    assert_eq!(format!("{:x}", Sha256::digest(&bytes)), vector["sha256"]);
    assert_eq!(record.sign(rid, key).expect("sign"), vector["sig"]);
    assert!(record.sign("bad", key).is_err());
}

#[test]
fn bridge_vectors_v1() {
    let v = vectors();
    let d = &v["derived"];
    let secret = seed(&d["context_secret"]);
    let id = context_id(&secret, string(&d["provider"]), string(&d["account"]), string(&d["context"]));
    assert_eq!(id, d["context_id"]);
    assert_eq!(context_commitment(&secret), d["context_commitment"]);
    assert_eq!(customer_id(string(&d["bot"]), &id), d["customer"]);
    assert_eq!(code_hash(&seed(&d["code"])), d["code_hash"]);

    let key = MachineKey::from_seed(&seed(&v["machine_secret"]));
    assert_eq!(key.public(), v["machine_key"]);
    let rid = string(&v["republic_id"]);
    for row in v["signed"].as_array().expect("signed") {
        let r = row["record"].clone();
        match string(&row["kind"]) {
            "redemption" => check(serde_json::from_value::<Redemption>(r).expect("redemption"), row, rid, &key),
            "contact" => check(serde_json::from_value::<Contact>(r).expect("contact"), row, rid, &key),
            "report" => check(serde_json::from_value::<Report>(r).expect("report"), row, rid, &key),
            "event" => {
                let event: Event = serde_json::from_value(r).expect("event");
                assert_eq!(event.id(), row["event_id"]);
                assert_eq!(event.digest(rid).expect("digest"), row["event_digest"]);
                check(event, row, rid, &key);
            }
            _ => panic!("unknown vector kind"),
        }
    }
}

#[test]
fn invalid_records_are_never_signed() {
    let v = vectors();
    let rid = string(&v["republic_id"]);
    let key = MachineKey::from_seed(&seed(&v["machine_secret"]));
    let rows = &v["signed"];
    let bad = |i: usize, field: &str, value: Value| {
        let mut r = rows[i]["record"].clone();
        r[field] = value;
        let result = match string(&rows[i]["kind"]) {
            "redemption" => serde_json::from_value::<Redemption>(r).expect("redemption").sign(rid, &key),
            "contact" => serde_json::from_value::<Contact>(r).expect("contact").sign(rid, &key),
            "event" => serde_json::from_value::<Event>(r).expect("event").sign(rid, &key),
            "report" => serde_json::from_value::<Report>(r).expect("report").sign(rid, &key),
            _ => panic!("unknown kind"),
        };
        assert!(result.is_err(), "row {i}, {field}");
    };
    for context in ["0", "+1", "-0", "01", " 7", "9223372036854775808"] {
        bad(0, "context", json!(context));
        bad(1, "context", json!(context));
    }
    bad(0, "code", json!("A".repeat(64)));
    bad(0, "op", json!("a".repeat(63)));
    bad(0, "invite", json!(""));
    bad(1, "name", json!("é".repeat(513)));
    bad(1, "username", json!(""));
    bad(1, "username", json!("a".repeat(65)));
    bad(3, "customer", json!("0".repeat(16)));
    bad(3, "gen", json!(0));
    bad(5, "gen", json!(1));
    bad(5, "edits", Value::Null);
    bad(3, "edits", rows[3]["event_id"].clone());
    for id in ["m:0", "m:01", "m:4294967296", "m:1:", "other"] {
        bad(3, "provider_event", json!(id));
    }
    for id in ["e:17:0:1", "e:17:1:01", "e:17:1", "e:17:1:2:3"] {
        bad(5, "provider_event", json!(id));
    }
    bad(3, "omitted", json!("unknown"));
    bad(3, "text", Value::Null);
    bad(3, "text", json!(""));
    bad(3, "text", json!("x".repeat(65537)));
    bad(3, "reply_to", json!({"to":"message", "reference":"a b"}));
    bad(3, "reply_to", json!({"to":"event", "event":"x"}));
    let file = &rows[5]["record"]["files"][0];
    bad(5, "files", json!(vec![file; 9]));
    for field in ["mime", "name", "sha256"] {
        let mut changed = file.clone();
        changed[field] = json!("");
        bad(5, "files", json!([changed]));
    }
    bad(6, "step", json!({"step":"begun", "parts":[]}));
    bad(6, "step", json!({"step":"begun", "parts":vec![rid; 1025]}));
    bad(6, "step", json!({"step":"begun", "parts":["bad"]}));
    bad(7, "step", json!({"step":"accepted", "part":1024, "reference":"1"}));
    bad(7, "step", json!({"step":"accepted", "part":1, "reference":"x".repeat(129)}));
    bad(8, "step", json!({"step":"refused", "part":0, "reason":"x".repeat(257)}));
    bad(9, "step", json!({"step":"uncertain", "part":1024, "reason":""}));
}

#[test]
fn every_omitted_word_can_stand_alone() {
    let v = vectors();
    let mut r = v["signed"][3]["record"].clone();
    r["text"] = Value::Null;
    for word in v["omitted_words"].as_array().expect("omitted words") {
        r["omitted"] = word.clone();
        let event: Event = serde_json::from_value(r.clone()).expect("event");
        event.signed_bytes(string(&v["republic_id"])).expect("omitted content");
    }
}
