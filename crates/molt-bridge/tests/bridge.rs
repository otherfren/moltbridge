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

/// The examples' bots: ..b1 is Telegram's, ..b2 of Teams, ..b3 of email.
fn provider(record: &Value) -> &'static str {
    match string(&record["bot"]) {
        "00000000000000b2" => "teams",
        "00000000000000b3" => "email",
        _ => "telegram",
    }
}

fn check(record: impl Signed + Serialize, vector: &Value, rid: &str, key: &MachineKey) {
    assert_eq!(serde_json::to_value(&record).expect("write"), vector["record"]);
    let provider = provider(&vector["record"]);
    let bytes = record.signed_as(provider, rid).expect("signed bytes");
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, vector["bytes"]);
    assert_eq!(format!("{:x}", Sha256::digest(&bytes)), vector["sha256"]);
    assert_eq!(record.sign_as(provider, rid, key).expect("sign"), vector["sig"]);
    assert!(record.sign_as(provider, "bad", key).is_err());
    // a record of another messenger's spelling is not Telegram's
    assert_eq!(record.sign(rid, key).is_ok(), provider == "telegram" || vector["kind"] == "report");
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
    for part in [&d["whole_part"], &d["whole_part_of_files"]] {
        let files: Vec<&str> = part["files"].as_array().expect("files").iter().map(string).collect();
        assert_eq!(whole_part(part["text"].as_str(), &files), part["digest"]);
    }
    assert_eq!(v["omitted_why_words"], json!(WHYS));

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
                // the digest is that of the signed bytes, which `check` compares
                assert_eq!(row["event_digest"], row["sha256"]);
                if provider(&row["record"]) == "telegram" {
                    assert_eq!(event.digest(rid).expect("digest"), row["event_digest"]);
                }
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
        let provider = provider(&r);
        r[field] = value;
        let result = match string(&rows[i]["kind"]) {
            "redemption" => serde_json::from_value::<Redemption>(r).expect("redemption").sign_as(provider, rid, &key),
            "contact" => serde_json::from_value::<Contact>(r).expect("contact").sign_as(provider, rid, &key),
            "event" => serde_json::from_value::<Event>(r).expect("event").sign_as(provider, rid, &key),
            "report" => serde_json::from_value::<Report>(r).expect("report").sign_as(provider, rid, &key),
            _ => panic!("unknown kind"),
        };
        assert!(result.is_err(), "row {i}, {field}");
    };
    // 0 a redemption; 2 a contact, 4 of Teams, 5 of email; 6 a message, 8 an edit with a file, 9 a file left out,
    // 10 a deletion at Teams, 11 a mail; 12 to 15 begun, accepted, refused, uncertain
    for context in ["0", "+1", "-0", "01", " 7", "9223372036854775808"] {
        bad(0, "context", json!(context));
        bad(2, "context", json!(context));
    }
    let tenant = "0a1b2c3d-0000-4000-8000-000000000001";
    for context in ["7", tenant, &format!("{tenant}/"), &format!("{tenant}/{}", tenant.to_uppercase()), &format!("{tenant}/{tenant}/{tenant}")] {
        bad(4, "context", json!(context));
    }
    for context in ["7", "zoe", "@firm.example", "zoe@", "Zoe@firm.example", "zoe@firm@example", "zoe @firm.example"] {
        bad(5, "context", json!(context));
    }
    bad(0, "gen", json!(0));
    bad(0, "code", json!("A".repeat(64)));
    bad(0, "op", json!("a".repeat(63)));
    bad(0, "invite", json!(""));
    bad(2, "name", json!("é".repeat(513)));
    bad(2, "username", json!(""));
    bad(2, "username", json!("a".repeat(321)));
    for home in ["", "é", "a\nb", &"a".repeat(129)] {
        bad(4, "home", json!(home));
    }
    bad(6, "customer", json!("0".repeat(16)));
    bad(6, "gen", json!(0));
    bad(8, "gen", json!(1));
    bad(8, "edits", Value::Null);
    bad(6, "edits", rows[6]["event_id"].clone());
    for id in ["m:0", "m:01", "m:4294967296", "m:1:", "other"] {
        bad(6, "provider_event", json!(id));
    }
    for id in ["e:17:0:1", "e:17:1:01", "e:17:1", "e:17:1:2:3"] {
        bad(8, "provider_event", json!(id));
    }
    for id in ["e:1798200000123:0", "e:1798200000123:1:2", "e:1798200000123:18446744073709551616"] {
        bad(10, "provider_event", json!(id));
    }
    for id in ["m:17", "m:abab", &format!("m:{}", "AB".repeat(32)), &format!("e:{}:1", "ab".repeat(32))] {
        bad(11, "provider_event", json!(id));
    }
    bad(6, "omitted", json!("unknown"));
    bad(6, "text", Value::Null);
    bad(6, "text", json!(""));
    bad(6, "text", json!("x".repeat(65537)));
    bad(6, "reply_to", json!({"to":"message", "reference":"a b"}));
    bad(6, "reply_to", json!({"to":"message", "reference":"x".repeat(257)}));
    bad(6, "reply_to", json!({"to":"event", "event":"x"}));
    // a why stands beside what was left out, in one of its words
    bad(6, "omitted_why", json!("gone"));
    bad(9, "omitted_why", json!("too large"));
    bad(9, "omitted", Value::Null);
    // deleted is an edit, and nothing but that
    bad(6, "omitted", json!("deleted"));
    bad(10, "text", json!("x"));
    bad(10, "omitted_why", json!("gone"));
    bad(10, "files", json!([rows[8]["record"]["files"][0]]));
    let file = &rows[8]["record"]["files"][0];
    bad(8, "files", json!(vec![file; 9]));
    for field in ["mime", "name", "sha256"] {
        let mut changed = file.clone();
        changed[field] = json!("");
        bad(8, "files", json!([changed]));
    }
    bad(12, "step", json!({"step":"begun", "parts":[]}));
    bad(12, "step", json!({"step":"begun", "parts":vec![rid; 1025]}));
    bad(12, "step", json!({"step":"begun", "parts":["bad"]}));
    bad(13, "step", json!({"step":"accepted", "part":1024, "reference":"1"}));
    bad(13, "step", json!({"step":"accepted", "part":1, "reference":"x".repeat(257)}));
    bad(14, "step", json!({"step":"refused", "part":0, "reason":"x".repeat(257)}));
    bad(15, "step", json!({"step":"uncertain", "part":1024, "reason":""}));
}

#[test]
fn the_longest_ids_and_names_of_the_contract_are_signed() {
    let v = vectors();
    let rid = string(&v["republic_id"]);
    let key = MachineKey::from_seed(&seed(&v["machine_secret"]));
    let rows = &v["signed"];
    let mut contact = rows[2]["record"].clone();
    contact["username"] = json!("a".repeat(320));
    serde_json::from_value::<Contact>(contact).expect("contact").sign(rid, &key).expect("username");
    let mut event = rows[6]["record"].clone();
    event["reply_to"] = json!({"to":"message", "reference":"x".repeat(256)});
    serde_json::from_value::<Event>(event).expect("event").sign(rid, &key).expect("reference");
    let mut report = rows[13]["record"].clone();
    report["step"] = json!({"step":"accepted", "part":1, "reference":"x".repeat(256)});
    serde_json::from_value::<Report>(report).expect("report").sign(rid, &key).expect("reference");
}

#[test]
fn every_omitted_word_can_stand_alone() {
    let v = vectors();
    let mut r = v["signed"][6]["record"].clone();
    r["text"] = Value::Null;
    for word in v["omitted_words"].as_array().expect("omitted words").iter().filter(|w| *w != "deleted") {
        r["omitted"] = word.clone();
        let event: Event = serde_json::from_value(r.clone()).expect("event");
        event.signed_bytes(string(&v["republic_id"])).expect("omitted content");
    }
}
