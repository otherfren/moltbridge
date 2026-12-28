//! The bridge's client against `bridge_calls_v1.json`, the file MoltRepublic answers by.

use std::time::Duration;

use molt_bridge::bridge::*;
use molt_bridge::net::{Client, Dialer};
use molt_bridge::store::Private;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use BridgeRefusal as No;

const KEY: &str = "molt_ext_invented";

fn calls() -> Value {
    serde_json::from_str(include_str!("bridge_calls_v1.json")).expect("examples")
}

fn list(v: &Value) -> &Vec<Value> {
    v.as_array().expect("list")
}

fn text(v: &Value) -> &str {
    v.as_str().expect("text")
}

struct Seen {
    head: String,
    body: Vec<u8>,
}

/// Answers one call and hands out what came in.
async fn door(status: u64, retry_after: Option<u64>, body: String) -> (Api, JoinHandle<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let origin = format!("http://{}", listener.local_addr().expect("address"));
    let seen = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut all = Vec::new();
        let (end, length) = loop {
            let mut buf = [0; 4096];
            let n = stream.read(&mut buf).await.expect("read");
            assert!(n > 0, "request cut off");
            all.extend_from_slice(&buf[..n]);
            if let Some(end) = all.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&all[..end]).to_lowercase();
                let length = head.lines().find_map(|l| l.strip_prefix("content-length:"));
                break (end + 4, length.map_or(0, |l| l.trim().parse::<usize>().expect("length")));
            }
        };
        while all.len() < end + length {
            let mut buf = [0; 4096];
            let n = stream.read(&mut buf).await.expect("read");
            assert!(n > 0, "body cut off");
            all.extend_from_slice(&buf[..n]);
        }
        let retry = retry_after.map(|s| format!("Retry-After: {s}\r\n")).unwrap_or_default();
        let reply = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{retry}Connection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(reply.as_bytes()).await.expect("write");
        Seen { head: String::from_utf8_lossy(&all[..end]).into_owned(), body: all[end..].to_vec() }
    });
    let http = Client::new(&origin, Dialer::loopback()).expect("client");
    (Api::new(http, Private::new(KEY)), seen)
}

fn by_machine<T: serde::de::DeserializeOwned>(v: &Value) -> ByMachine<T> {
    ByMachine {
        said: serde_json::from_value(v["said"].clone()).expect("said"),
        pk: text(&v["pk"]).into(),
        sig: text(&v["sig"]).into(),
    }
}

fn query(call: &Value, name: &str) -> String {
    let all = call["query"].as_str().unwrap_or_default();
    all.split('&').find_map(|pair| pair.strip_prefix(&format!("{name}="))).unwrap_or_default().to_owned()
}

fn word(v: &impl std::fmt::Debug) -> String {
    let mut out = String::new();
    for c in format!("{v:?}").chars().take_while(char::is_ascii_alphabetic) {
        if c.is_uppercase() && !out.is_empty() {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

fn stop(s: Option<Stop>) -> Value {
    match s {
        None => Value::Null,
        Some(Stop::Held { until }) => json!({"why": "held", "until": until}),
        Some(Stop::Seats { have, need }) => json!({"why": "seats", "have": have, "need": need}),
        Some(s) => json!({"why": word(&s)}),
    }
}

fn secret(p: &Option<Private>) -> Value {
    p.as_ref().map_or(Value::Null, |p| json!(p.expose()))
}

/// The call an example belongs to, with `request` as its body, and its answer as the door would write it.
async fn run(api: &Api, call: &Value, request: Option<&Value>) -> Result<Value, Error> {
    let path = text(&call["path"]);
    let first = || request.unwrap_or_else(|| &call["requests"][0]);
    Ok(match (text(&call["method"]), path) {
        ("GET", "/v1/bridge/bots") => {
            let b = api.bots().await?;
            let bots: Vec<_> = b.bots.iter().map(|b| json!({
                "bot": b.bot, "provider": b.provider, "account": b.account, "pk": b.pk, "state": word(&b.state),
                "secret": secret(&b.secret),
                "invites": b.invites.iter().map(|i| json!({"invite": i.invite, "code": i.code.expose(), "until": i.until}))
                    .collect::<Vec<_>>(),
            })).collect();
            json!({"republic": b.rid, "polls_per_min": b.polls_per_min, "checks_per_min": b.checks_per_min, "bots": bots})
        }
        ("GET", "/v1/bridge/customers") => {
            let page = api.customers(&query(call, "bot"), &query(call, "after")).await?;
            let rows: Vec<_> = page.iter().map(|c| json!({
                "customer": c.customer, "context_id": c.context_id, "context": secret(&c.context),
                "generation": c.generation, "state": word(&c.state), "held_until": c.held_until,
            })).collect();
            json!({"customers": rows, "next": page.next})
        }
        ("POST", "/v1/bridge/contacts") => match api.contact(by_machine(first())).await? {
            ContactResult::Stored => json!({"result": "stored"}),
            ContactResult::Outdated { at_ms } => json!({"result": "outdated", "at_ms": at_ms}),
        },
        ("POST", "/v1/bridge/redemptions") => match api.redeem(by_machine(first())).await? {
            AdmissionState::Admitted { generation } => json!({"state": "admitted", "generation": generation}),
            other => json!({"state": word(&other)}),
        },
        ("POST", "/v1/bridge/events") => {
            let results = api.events(list(&first()["events"]).iter().map(by_machine).collect()).await?;
            let results: Vec<_> = results.iter().map(|r| match r {
                EventResult::Limit { retry_after } => json!({"result": "limit", "retry_after": retry_after}),
                EventResult::Held { until } => json!({"result": "held", "until": until}),
                other => json!({"result": word(other)}),
            }).collect();
            json!({"results": results})
        }
        ("GET", "/v1/bridge/actions") => {
            let after = query(call, "after");
            let page = api.actions(&query(call, "bot"), Some(after.as_str()).filter(|a| !a.is_empty())).await?;
            let rows: Vec<_> = page.iter().map(|a| {
                json!({"action": a.action, "customer": a.customer, "state": word(&a.state), "stop": stop(a.stop),
                    "answers": a.answers, "machine": a.machine})
            }).collect();
            json!({"actions": rows, "next": page.next})
        }
        ("GET", _) if path.starts_with("/v1/bridge/actions/") => {
            let v = api.action(path.rsplit('/').next().expect("id")).await?;
            let results: Map<String, Value> = v.results.iter().map(|(part, r)| (part.to_string(), match r {
                PartResult::Accepted { reference } => json!({"result": "accepted", "reference": reference}),
                PartResult::Refused { reason } => json!({"result": "refused", "reason": reason.expose()}),
                PartResult::Uncertain { reason } => json!({"result": "uncertain", "reason": reason.expose()}),
            })).collect();
            let files: Vec<_> = v.files.iter().map(|f| json!({
                "name": f.name.expose(), "mime": f.mime.expose(), "size": f.size, "sha256": f.sha256,
            })).collect();
            json!({
                "action": v.action, "bot": v.bot, "customer": v.customer, "gen": v.gen, "state": word(&v.state),
                "until": v.until, "stop": stop(v.stop), "next": v.next, "parts": v.parts, "results": results,
                "contradicted": v.contradicted, "text": secret(&v.text), "files": files, "answers": v.answers,
                "begun": v.begun.as_ref().map(|b| json!({"machine": b.machine, "at": b.at})),
                "machine": v.machine.expect("told"),
            })
        }
        ("POST", "/v1/bridge/receipts") => {
            let told = api.report(by_machine(first())).await?;
            json!({"result": word(&told.result), "stop": stop(told.stop)})
        }
        other => panic!("no call for {other:?}"),
    })
}

#[tokio::test]
async fn every_request_goes_out_as_its_example() {
    let all = calls();
    for call in list(&all["calls"]) {
        let get = [Value::Null];
        let requests = if text(&call["method"]) == "GET" { &get[..] } else { &list(&call["requests"])[..] };
        assert!(!requests.is_empty(), "{}", call["path"]);
        for request in requests {
            let mut body = call["answers"][0]["body"].clone();
            // a result for each event sent
            if let (Some(events), Some(results)) = (request["events"].as_array(), body["results"].as_array().cloned()) {
                body["results"] = json!(vec![results[0].clone(); events.len()]);
            }
            let (api, seen) = door(200, None, body.to_string()).await;
            run(&api, call, Some(request)).await.expect("answer");
            let seen = seen.await.expect("door");
            let mut lines = seen.head.lines();
            let target = match call["query"].as_str().filter(|q| !q.is_empty()) {
                Some(q) => format!("{}?{q}", text(&call["path"])),
                None => text(&call["path"]).to_owned(),
            };
            let method = text(&call["method"]);
            assert_eq!(lines.next(), Some(format!("{method} {target} HTTP/1.1").as_str()));
            let headers: Vec<String> = lines.map(str::to_lowercase).collect();
            assert!(headers.contains(&format!("authorization: bearer {KEY}")), "{target}");
            assert_eq!(headers.contains(&"content-type: application/json".to_owned()), method == "POST", "{target}");
            if method == "POST" {
                let body: Value = serde_json::from_slice(&seen.body).expect("json");
                assert_eq!(&body, request, "{target}");
            } else {
                assert!(seen.body.is_empty());
            }
        }
    }
}

#[tokio::test]
async fn every_answer_is_read_as_the_door_wrote_it() {
    let all = calls();
    for call in list(&all["calls"]) {
        for answer in list(&call["answers"]) {
            let (api, _) = door(answer["status"].as_u64().expect("status"), None, answer["body"].to_string()).await;
            // an answer for each event sent
            let events = answer["body"]["results"].as_array().map(|r| {
                json!({"events": vec![call["requests"][0]["events"][0].clone(); r.len()]})
            });
            let read = run(&api, call, events.as_ref()).await.unwrap_or_else(|e| panic!("{}: {e}", answer["name"]));
            assert_eq!(read, answer["body"], "{}", answer["name"]);
        }
    }
}

fn expected(r: &Value) -> No {
    let b = &r["body"];
    match text(&b["error"]) {
        "invalid_key" => No::InvalidKey,
        "forbidden" => No::Forbidden,
        "rate_limited" => No::RateLimited,
        "too_large" => No::TooLarge,
        "bad_request" => No::BadRequest,
        "no_bridge" => No::NoBridge,
        "not_synced" => No::NotSynced,
        "busy" => No::Busy,
        "not_your_bot" => No::NotYourBot,
        "machine" => No::Machine,
        "malformed" => No::Malformed { why: Private::new(text(&b["message"])) },
        "not_found" => No::NotFound,
        "conflict" => No::Conflict,
        "ahead" => No::Ahead,
        "wrong_gen" => No::WrongGen { gen: b["gen"].as_u64().expect("gen") as u32 },
        "op_reused" => No::OpReused,
        "unknown_customer" => No::UnknownCustomer,
        "not_begun" => No::NotBegun,
        "part_before" => No::PartBefore { part: b["part"].as_u64().expect("part") as u32 },
        "stopped" => No::Stopped { stop: match (text(&b["stop"]["why"]), b["stop"]["until"].as_u64()) {
            ("waits", _) => Stop::Waits,
            ("displaced", _) => Stop::Displaced,
            ("held", Some(until)) => Stop::Held { until },
            ("paused", _) => Stop::Paused,
            ("generation_over", _) => Stop::GenerationOver,
            ("earlier", _) => Stop::Earlier,
            ("uncertain", _) => Stop::Uncertain,
            ("contradicts", _) => Stop::Contradicts,
            ("ended", _) => Stop::Ended,
            other => panic!("stop {other:?}"),
        } },
        other => panic!("refusal {other}"),
    }
}

#[tokio::test]
async fn every_refusal_is_read_with_its_word_and_its_wait() {
    let all = calls();
    let refusals = list(&all["refusals"]);
    for call in list(&all["calls"]) {
        let words = list(&call["refusals"]).iter().chain(list(&all["any_call"])).map(text);
        for w in words {
            let examples: Vec<_> = refusals.iter().filter(|r| text(&r["body"]["error"]) == w).collect();
            assert!(!examples.is_empty(), "{w}");
            for r in examples {
                let wait = r["retry_after"].as_u64();
                let (api, _) = door(r["status"].as_u64().expect("status"), wait, r["body"].to_string()).await;
                let no = expected(r);
                assert_eq!(no.to_string(), w);
                assert_eq!(run(&api, call, None).await, Err(Error::Refused(no)), "{} {w}", call["path"]);
                let rest = api.rest().map(|d| d.as_secs());
                assert_eq!(rest.is_some(), wait.is_some(), "{w}");
                assert!(rest.is_none_or(|s| s <= wait.expect("wait") && s + 2 >= wait.expect("wait")));
            }
        }
    }
}

#[tokio::test]
async fn an_upload_counts_only_with_the_digest_and_size_of_what_was_sent() {
    // of `turquoise bytes`
    let sha256 = "940fa1b93dcadc8172d149fa7c30efb2dc0a5bf9983f8cc9a6ed2cf488aef050";
    for (body, taken) in [
        (json!({"sha256": sha256, "size": 15}), true),
        (json!({"sha256": "ab".repeat(32), "size": 15}), false),
        (json!({"sha256": sha256, "size": 14}), false),
        (json!({"sha256": sha256}), false),
        (json!({"size": 15}), false),
    ] {
        let (api, _seen) = door(201, None, body.to_string()).await;
        assert_eq!(api.upload(b"turquoise bytes".to_vec()).await, if taken { Ok(()) } else { Err(Error::MaybeSent) }, "{body}");
    }
}

fn call<'a>(all: &'a Value, method: &str, path: &str) -> &'a Value {
    list(&all["calls"]).iter().find(|c| c["method"] == method && text(&c["path"]).starts_with(path)).expect("call")
}

#[tokio::test]
async fn a_word_not_known_is_taken_by_its_status_and_never_as_leave_to_go_on() {
    let all = calls();
    let receipts = call(&all, "POST", "/v1/bridge/receipts");
    let (api, _) = door(409, None, json!({"error": "invented", "message": "x"}).to_string()).await;
    assert_eq!(run(&api, receipts, None).await, Err(Error::Refused(No::Other { status: 409 })));
    let (api, _) = door(409, None, json!({"error": "stopped", "message": "x", "stop": {"why": "invented"}}).to_string()).await;
    assert_eq!(run(&api, receipts, None).await, Err(Error::Refused(No::Stopped { stop: Stop::Unknown })));
    let (api, _) = door(409, None, json!({"error": "stopped", "message": "x"}).to_string()).await;
    assert_eq!(run(&api, receipts, None).await, Err(Error::Refused(No::Stopped { stop: Stop::Unknown })));

    // an answer to a report with a word of tomorrow is no leave to send
    let (api, _) = door(200, None, json!({"result": "not_yet", "stop": null}).to_string()).await;
    let told = api.report(by_machine(&receipts["requests"][0])).await.expect("answer");
    assert_eq!((told.result, told.stop), (ReportResult::Unknown, None));
    let (api, _) = door(200, None, json!({"result": "stored", "stop": {"why": "invented"}}).to_string()).await;
    assert_eq!(api.report(by_machine(&receipts["requests"][0])).await.expect("answer").stop, Some(Stop::Unknown));
    let (api, _) = door(200, None, json!({"result": "stored"}).to_string()).await;
    assert_eq!(api.report(by_machine(&receipts["requests"][0])).await, Err(Error::MaybeSent));

    let events = call(&all, "POST", "/v1/bridge/events");
    let (api, _) = door(200, None, json!({"results": [{"result": "invented"}]}).to_string()).await;
    let sent = vec![by_machine(&events["requests"][0]["events"][0])];
    assert_eq!(api.events(sent).await, Ok(vec![EventResult::Unknown]));
    // an answer for each event, or none counts
    let (api, _) = door(200, None, json!({"results": []}).to_string()).await;
    let sent = vec![by_machine(&events["requests"][0]["events"][0])];
    assert_eq!(api.events(sent).await, Err(Error::MaybeSent));

    let customers = call(&all, "GET", "/v1/bridge/customers");
    let mut body = customers["answers"][0]["body"].clone();
    body["customers"][0]["state"] = json!("invented");
    let (api, _) = door(200, None, body.to_string()).await;
    assert_eq!(api.customers(&query(customers, "bot"), "").await.expect("page")[0].state, CustomerState::Unknown);

    let action = call(&all, "GET", "/v1/bridge/actions/");
    let mut body = action["answers"][1]["body"].clone();
    body["state"] = json!("invented");
    let (api, _) = door(200, None, body.to_string()).await;
    let v = api.action(text(&body["action"])).await.expect("view");
    assert_eq!((v.state, v.stop, v.text.is_none()), (DeliveryState::Unknown, Some(Stop::Unknown), true));

    let bots = call(&all, "GET", "/v1/bridge/bots");
    let mut body = bots["answers"][0]["body"].clone();
    body["bots"][0]["state"] = json!("invented");
    let (api, _) = door(200, None, body.to_string()).await;
    assert_eq!(api.bots().await.expect("bots").bots[0].state, BotState::Paused);
}

#[tokio::test]
async fn an_answer_that_does_not_read_may_have_counted() {
    let all = calls();
    for c in list(&all["calls"]) {
        for (status, body) in [(200, "{}"), (200, "[]"), (200, "no json"), (500, "<html>"), (409, "{}")] {
            let (api, _) = door(status, None, body.into()).await;
            assert_eq!(run(&api, c, None).await, Err(Error::MaybeSent), "{} {status} {body}", c["path"]);
        }
    }
    // another reply than the one asked for
    let action = call(&all, "GET", "/v1/bridge/actions/");
    let (api, _) = door(200, None, action["answers"][0]["body"].to_string()).await;
    assert_eq!(api.action(&"9".repeat(64)).await.map(|_| ()), Err(Error::MaybeSent));
}

#[tokio::test]
async fn nothing_is_sent_that_the_door_would_not_read() {
    let all = calls();
    let events = call(&all, "POST", "/v1/bridge/events");
    let one = || by_machine::<Event>(&events["requests"][0]["events"][0]);
    let http = Client::new("http://127.0.0.1:9", Dialer::loopback()).expect("client");
    let api = Api::new(http, Private::new(KEY));
    assert_eq!(api.events((0..33).map(|_| one()).collect()).await, Err(Error::Refused(No::TooLarge)));
    assert_eq!(api.events(Vec::new()).await, Ok(Vec::new()));
    for id in ["", "x", "../bots", &"A".repeat(64), &"a".repeat(63)] {
        assert_eq!(api.action(id).await.map(|_| ()), Err(Error::Refused(No::NotFound)), "{id}");
    }
    for bot in ["", "b1", "00000000000000b1&x=1"] {
        assert_eq!(api.customers(bot, "").await.map(|_| ()), Err(Error::Refused(No::NotYourBot)), "{bot}");
        assert_eq!(api.actions(bot, None).await.map(|_| ()), Err(Error::Refused(No::NotYourBot)), "{bot}");
    }
    assert_eq!(api.customers("00000000000000b1", "x&y").await.map(|_| ()), Err(Error::Refused(No::Malformed { why: Private::new("") })));
    // nobody listens: surely not sent
    assert_eq!(api.bots().await.map(|_| ()), Err(Error::NotSent));
    assert!(!format!("{api:?}").contains(KEY));
}

#[tokio::test]
async fn the_door_names_the_protocol_or_the_bridge_stops() {
    for (body, speaks) in [
        (json!({"schema_version": 1, "bridge_protocols": ["molt-bridge-v1"]}), true),
        (json!({"schema_version": 1, "bridge_protocols": ["molt-bridge-v2", "molt-bridge-v1"]}), true),
        (json!({"schema_version": 1, "bridge_protocols": ["molt-bridge-v2"]}), false),
        (json!({"schema_version": 1, "bridge_protocols": []}), false),
        (json!({"schema_version": 1}), false),
    ] {
        let (api, seen) = door(200, None, body.to_string()).await;
        assert_eq!(api.speaks().await, Ok(speaks), "{body}");
        assert!(seen.await.expect("door").head.starts_with("GET /v1/capabilities HTTP/1.1"));
    }
    let (api, _) = door(401, None, json!({"error": "invalid_key", "message": "x"}).to_string()).await;
    assert_eq!(api.speaks().await, Err(Error::Refused(No::InvalidKey)));
    let _ = Duration::ZERO;
}

#[tokio::test]
async fn a_wait_is_kept_though_the_refusal_does_not_read() {
    for (status, body) in [(503, "<html>"), (429, "")] {
        let (api, _) = door(status, Some(120), body.into()).await;
        assert_eq!(api.bots().await.err(), Some(Error::MaybeSent));
        assert!(api.rest().is_some_and(|d| d.as_secs() > 100));
    }
}

#[tokio::test]
async fn a_field_that_is_new_at_a_file_of_a_reply_is_no_fault() {
    let all = calls();
    let call = call(&all, "GET", "/v1/bridge/actions/");
    let with = |a: &&Value| a["body"]["files"].as_array().is_some_and(|f| !f.is_empty());
    let answer = list(&call["answers"]).iter().find(with).expect("an example with files");
    let mut body = answer["body"].clone();
    body["files"][0]["scanned"] = json!(true);
    let (api, _) = door(200, None, body.to_string()).await;
    assert_eq!(run(&api, call, None).await.expect("reads"), answer["body"]);
}

#[tokio::test]
async fn no_wait_the_door_names_is_longer_than_an_hour() {
    for wait in [3601, 10_000_000, u64::MAX] {
        for body in [json!({"error": "busy", "retry_after_seconds": wait}), json!({"error": "busy"})] {
            let (api, _) = door(503, Some(wait), body.to_string()).await;
            assert_eq!(api.bots().await.err(), Some(Error::Refused(No::Busy)));
            assert!(api.rest().is_some_and(|d| (3500..=3600).contains(&d.as_secs())), "{wait}: {:?}", api.rest());
        }
    }
}

#[tokio::test]
async fn a_fault_before_the_dao_asks_for_a_short_wait_and_an_answer_that_does_not_read_for_none() {
    for (status, waits) in [(502, true), (500, true), (404, false), (200, false)] {
        let (api, _) = door(status, None, "<html>".into()).await;
        assert_eq!(api.bots().await.err(), Some(Error::MaybeSent));
        assert_eq!(api.rest().is_some(), waits, "{status}");
    }
}
