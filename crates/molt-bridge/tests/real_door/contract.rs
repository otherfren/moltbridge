//! What a client meets at the door, step by step. Each step is written down, so the real
//! and the fake door can be compared line by line.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use molt_bridge::testing::door::Mode;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::door::{Door, Limits, WIDE};
use super::wire::{parse, Call, Reply};

/// A valid id nobody has.
const NOBODY: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

type Part = (&'static str, for<'a> fn(&'a mut Contract) -> Pin<Box<dyn Future<Output = ()> + 'a>>);

pub struct Contract {
    pub door: Door,
    pub lines: Vec<String>,
    ids: Vec<String>,
    names: u32,
}

/// Ids by the order they came up in, times by their kind.
fn plain(v: &mut Value, name: &str, ids: &mut Vec<String>) {
    match v {
        Value::Object(all) => all.iter_mut().for_each(|(k, v)| plain(v, k, ids)),
        Value::Array(all) => all.iter_mut().for_each(|v| plain(v, name, ids)),
        Value::Number(_) if matches!(name, "received_at" | "available_until") => *v = json!("time"),
        // another seat may have it by now or not
        Value::String(s) if name == "intake" && (s == "stored" || s == "replicated") => *v = json!("taken in"),
        Value::String(s) if s.len() == 64 => {
            let n = ids.iter().position(|i| i == s).unwrap_or_else(|| {
                ids.push(s.clone());
                ids.len() - 1
            });
            *v = json!(format!("#{n}"));
        }
        // for people
        Value::String(_) if name == "message" => *v = json!("words"),
        _ => {}
    }
}

fn value(r: &Reply) -> Value {
    serde_json::from_slice(&r.body).unwrap_or(Value::Null)
}

fn id_of(r: &Reply) -> String {
    value(r)["id"].as_str().expect("an id").to_owned()
}

impl Contract {
    pub fn new(door: Door) -> Contract {
        Contract { door, lines: Vec::new(), ids: Vec::new(), names: 0 }
    }

    fn note(&mut self, what: &str, r: &Reply) {
        let mut v = value(r);
        assert!(v.is_object(), "{what}: {} {}", r.status, String::from_utf8_lossy(&r.body));
        let told = v["retry_after_seconds"].as_u64();
        assert_eq!(told, r.header("retry-after").and_then(|t| t.parse().ok()), "{what}: header and body");
        let mut after = r.header("retry-after").unwrap_or("-").to_owned();
        if v["error"] == "rate_limited" {
            assert!(told.is_some_and(|t| (1..=60).contains(&t)), "{what}: {v}");
            after = "within a minute".into();
            v["retry_after_seconds"] = json!(after);
        }
        plain(&mut v, "", &mut self.ids);
        let header = |name| r.header(name).unwrap_or("-");
        let (kind, allow, who) = (header("content-type"), header("allow"), header("www-authenticate"));
        self.lines.push(format!("{what}: {} {v} | {kind} | retry {after} | allow {allow} | auth {who}", r.status));
    }

    async fn call(&mut self, what: &str, method: &str, path: &str, body: &str) -> Reply {
        let r = self.door.call(method, path, body).await;
        self.note(what, &r);
        r
    }

    async fn get(&mut self, what: &str, path: String) -> Reply {
        self.call(what, "GET", &path, "").await
    }

    async fn post(&mut self, what: &str, path: String) -> Reply {
        self.call(what, "POST", &path, "").await
    }

    async fn submit(&mut self, what: &str, body: Value) -> Reply {
        self.call(what, "POST", "/v1/requests", &body.to_string()).await
    }

    /// A new request.
    async fn request(&mut self) -> String {
        self.names += 1;
        let name = format!("r{}", self.names);
        id_of(&self.submit("a request", json!({"idempotency_key": name, "text": "Hello?"})).await)
    }

    async fn look(&mut self, id: &str) {
        self.get("status", format!("/v1/requests/{id}/status")).await;
        self.get("result", format!("/v1/requests/{id}/result")).await;
        self.get("queue", "/v1/queue".into()).await;
    }

    /// The ids that confirm what is listed.
    async fn listed(&mut self) -> Vec<String> {
        let v = value(&self.get("queue", "/v1/queue".into()).await);
        let entries = v["entries"].as_array().expect("entries");
        entries.iter().map(|e| e["answer_id"].as_str().or(e["id"].as_str()).expect("id").to_owned()).collect()
    }

    async fn confirm(&mut self, id: &str) {
        self.post("confirm", format!("/v1/queue/{id}/confirm")).await;
    }

    async fn confirm_all(&mut self) {
        for id in self.listed().await {
            self.confirm(&id).await;
        }
    }

    pub async fn all(&mut self) {
        let parts: [Part; 12] = [
            ("submits", |c| Box::pin(c.submits())),
            ("refusals", |c| Box::pin(c.refusals())),
            ("addresses", |c| Box::pin(c.addresses())),
            ("answers", |c| Box::pin(c.answers())),
            ("order", |c| Box::pin(c.order())),
            ("messages", |c| Box::pin(c.messages())),
            ("ends", |c| Box::pin(c.ends())),
            ("limits", |c| Box::pin(c.limits())),
            ("busy", |c| Box::pin(c.busy())),
            ("modes", |c| Box::pin(c.modes())),
            ("renewal", |c| Box::pin(c.renewal())),
            ("revocation", |c| Box::pin(c.revocation())),
        ];
        self.speak(&parts).await;
    }

    /// Takes the real door more than an hour.
    pub async fn slow(&mut self) {
        self.speak(&[("alone", |c| Box::pin(c.alone())), ("expiry", |c| Box::pin(c.expiry()))]).await;
    }

    async fn speak(&mut self, parts: &[Part]) {
        for (name, part) in parts {
            let start = std::time::Instant::now();
            self.lines.push(format!("--- {name}"));
            part(self).await;
            eprintln!("{name}: {:.1} s", start.elapsed().as_secs_f32());
        }
    }

    async fn submits(&mut self) {
        let id = id_of(&self.submit("new", json!({"idempotency_key": "a", "text": "one", "json": {"v": 1}})).await);
        self.submit("repeat", json!({"idempotency_key": "a", "text": "one", "json": {"v": 1}})).await;
        let spaced = r#"{"json": {"v" :1},"text":"one","about":null,"idempotency_key":"a"}"#;
        self.call("repeat with blanks", "POST", "/v1/requests", spaced).await;
        self.submit("other text", json!({"idempotency_key": "a", "text": "two", "json": {"v": 1}})).await;
        self.submit("without json", json!({"idempotency_key": "a", "text": "one"})).await;
        self.submit("same text, new name", json!({"idempotency_key": "b", "text": "one", "json": {"v": 1}})).await;
        self.submit("json alone", json!({"idempotency_key": "c", "json": [1, null, "\u{1f69a}"]})).await;
        self.submit("empty text", json!({"idempotency_key": "d", "text": "", "json": 0})).await;
        self.submit("the longest name", json!({"idempotency_key": "~".repeat(128), "text": "\u{0}\n"})).await;
        self.look(&id).await;
        self.get("status of nobody", format!("/v1/requests/{NOBODY}/status")).await;
        self.get("result of nobody", format!("/v1/requests/{NOBODY}/result")).await;
        self.post("withdrawal of nobody", format!("/v1/requests/{NOBODY}/cancel")).await;
        self.get("message of nobody", format!("/v1/messages/{NOBODY}")).await;
        self.confirm(NOBODY).await;
        self.get("no id", format!("/v1/requests/{}/status", id.to_uppercase())).await;
        self.confirm("x").await;
    }

    async fn refusals(&mut self) {
        let big = "x".repeat(65_536);
        let bodies = [
            "[]".into(),
            r#"["array","a",null,null]"#.into(),
            "{".into(),
            r#"{"text":"a"}"#.into(),
            r#"{"idempotency_key":"","text":"a"}"#.into(),
            r#"{"idempotency_key":"ä","text":"a"}"#.into(),
            format!(r#"{{"idempotency_key":"{}","text":"a"}}"#, "k".repeat(129)),
            r#"{"idempotency_key":"k"}"#.into(),
            r#"{"idempotency_key":"k","text":"","json":null}"#.into(),
            r#"{"idempotency_key":"k","text":"a","extra":1}"#.into(),
            r#"{"idempotency_key":"k","text":"a","text":"b"}"#.into(),
            r#"{"idempotency_key":"k","text":7}"#.into(),
            r#"{"idempotency_key":"k","json":{"a":[{"b":1,"b":2}]}}"#.into(),
            r#"{"idempotency_key":"k","json":[18446744073709551616]}"#.into(),
            r#"{"idempotency_key":"k","json":[-9223372036854775809]}"#.into(),
            r#"{"idempotency_key":"k","text":"a\ud800"}"#.into(),
            format!(r#"{{"idempotency_key":"k","text":"{big}","json":1}}"#),
            format!(r#"{{"idempotency_key":"k","text":"{big}x"}}"#),
            format!(r#"{{"idempotency_key":"k","text":"{}"}}"#, "\\u0001".repeat(90_000)),
            r#"{"idempotency_key":"k","text":"a","about":"x"}"#.into(),
            format!(r#"{{"idempotency_key":"k","text":"a","about":"{NOBODY}"}}"#),
        ];
        for (i, body) in bodies.iter().enumerate() {
            let shown: String = body.chars().take(60).collect();
            self.call(&format!("{i} {shown}"), "POST", "/v1/requests", body).await;
        }
        let fits = format!(r#"{{"idempotency_key":"k","text":"{}","json":{{ "n" : 18446744073709551615 }}}}"#, "x".repeat(65_510));
        self.call("the most that fits", "POST", "/v1/requests", &fits).await;
    }

    async fn addresses(&mut self) {
        let confirm = format!("/v1/queue/{NOBODY}/confirm");
        let calls: [(&str, &str, &str); 12] = [
            ("GET", "/v1/nothing", ""),
            ("GET", "/", ""),
            ("GET", "/v1/requests", ""),
            ("GET", "/v1/requests/", ""),
            ("POST", "/v1/queue", ""),
            ("DELETE", "/v1/queue", ""),
            ("OPTIONS", "/v1/queue", ""),
            ("GET", "/v1/queue?x=1", ""),
            ("GET", "/v1/queue/", ""),
            ("POST", &confirm, "{}"),
            ("GET", &confirm, ""),
            ("GET", "/mcp", ""),
        ];
        for (method, path, body) in calls {
            self.call(&format!("{method} {path}"), method, path, body).await;
        }
        let (port, key) = (self.door.port(), self.door.key.clone());
        let (good, own, other) = (format!("Bearer {key}"), format!("127.0.0.1:{port}"), "127.0.0.1:1".to_owned());
        let (lower, bare, basic) = (format!("bearer  {key} "), key.clone(), format!("Basic {key}"));
        let localhost = format!("LOCALHOST:{port}");
        let cases: Vec<(&str, Vec<(&str, &str)>)> = vec![
            ("port in the host", vec![("Host", &own), ("Authorization", &good)]),
            ("localhost", vec![("Host", "localhost"), ("Authorization", &good)]),
            ("any case", vec![("Host", &localhost), ("Authorization", &good)]),
            ("IPv6 name", vec![("Host", "[::1]"), ("Authorization", &good)]),
            ("another host", vec![("Host", "example.org"), ("Authorization", &good)]),
            ("another port", vec![("Host", &other), ("Authorization", &good)]),
            ("two hosts", vec![("Host", &own), ("Host", &own), ("Authorization", &good)]),
            ("a browser", vec![("Origin", "null"), ("Authorization", &good)]),
            ("a browser that hides it", vec![("Sec-Fetch-Site", "cross-site"), ("Authorization", &good)]),
            ("lower case", vec![("Authorization", &lower)]),
            ("no key", vec![]),
            ("no scheme", vec![("Authorization", &bare)]),
            ("another scheme", vec![("Authorization", &basic)]),
            ("two keys", vec![("Authorization", &good), ("Authorization", &good)]),
            ("a stranger", vec![("Authorization", "Bearer mrk_0000000000000000_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")]),
        ];
        for (what, headers) in cases {
            let r = self.door.raw(Call { method: "GET", path: "/v1/queue", headers: &headers, body: Vec::new() }).await;
            self.note(what, &r);
        }
        let absolute = format!("http://{own}/v1/queue");
        let auth = [("Authorization", good.as_str())];
        let r = self.door.raw(Call { method: "GET", path: &absolute, headers: &auth, body: Vec::new() }).await;
        self.note("a whole address", &r);
        for (what, kind) in [("no type", None), ("text", Some("text/plain")), ("with a charset", Some("Application/JSON; charset=utf-8"))] {
            let headers: Vec<_> = auth.into_iter().chain(kind.map(|k| ("Content-Type", k))).collect();
            let body = br#"{"idempotency_key":"t","text":"a"}"#.to_vec();
            let r = self.door.raw(Call { method: "POST", path: "/v1/requests", headers: &headers, body }).await;
            self.note(what, &r);
        }
        let huge = format!(r#"{{"idempotency_key":"k","text":"{}"}}"#, "x".repeat(600 * 1024));
        self.call("a huge body", "POST", "/v1/requests", &huge).await;
    }

    async fn answers(&mut self) {
        for (text, json) in [(Some("Five \u{1f69a}\n"), Some(json!({"cartons": 5}))), (Some("Five."), None), (None, Some(json!([5])))] {
            let id = self.request().await;
            self.door.answer(&id, text, json).await;
            self.look(&id).await;
            self.confirm(&id).await;
            let answer = self.listed().await.pop().expect("listed");
            self.get("result by the answer id", format!("/v1/requests/{answer}/result")).await;
            self.get("message by the answer id", format!("/v1/messages/{answer}")).await;
            self.confirm(&answer).await;
            self.confirm(&answer).await;
            self.look(&id).await;
            self.post("too late to withdraw", format!("/v1/requests/{id}/cancel")).await;
        }
    }

    /// By decision, whatever kind and whenever asked.
    async fn order(&mut self) {
        let (a, b) = (self.request().await, self.request().await);
        self.door.answer(&b, Some("b"), None).await;
        self.door.message(None, Some("m"), None).await;
        self.door.answer(&a, Some("a"), None).await;
        self.door.message(Some(&a), Some("n"), None).await;
        self.confirm_all().await;
        self.listed().await;
    }

    async fn messages(&mut self) {
        let id = self.request().await;
        self.door.message(Some(&id), Some("Tomorrow."), None).await;
        self.door.message(None, None, Some(json!({"n": 1}))).await;
        let all = self.listed().await;
        for m in &all {
            self.get("message", format!("/v1/messages/{m}")).await;
            self.get("status of a message", format!("/v1/requests/{m}/status")).await;
            self.get("result of a message", format!("/v1/requests/{m}/result")).await;
            self.post("withdrawal of a message", format!("/v1/requests/{m}/cancel")).await;
        }
        self.get("a request as a message", format!("/v1/messages/{id}")).await;
        self.submit("a reply", json!({"idempotency_key": "reply", "text": "Thanks.", "about": all[0]})).await;
        self.submit("the reply again", json!({"idempotency_key": "reply", "text": "Thanks.", "about": all[0]})).await;
        self.submit("about another", json!({"idempotency_key": "reply", "text": "Thanks.", "about": all[1]})).await;
        self.submit("about a request", json!({"idempotency_key": "reply2", "text": "Thanks.", "about": id})).await;
        self.confirm(&all[1]).await;
        self.listed().await;
        self.confirm(&all[0]).await;
        self.confirm(&all[0]).await;
        self.get("message, confirmed", format!("/v1/messages/{}", all[0])).await;
        self.submit("about a confirmed one", json!({"idempotency_key": "reply3", "text": "Thanks.", "about": all[0]})).await;
    }

    async fn ends(&mut self) {
        let id = self.request().await;
        self.door.discard(&id).await;
        self.look(&id).await;
        self.confirm(&id).await;
        let name = format!("r{}", self.names);
        self.submit("repeat of a discarded one", json!({"idempotency_key": name, "text": "Hello?"})).await;
        let id = self.request().await;
        self.post("withdraw", format!("/v1/requests/{id}/cancel")).await;
        self.door.withdraw(&id).await;
        self.look(&id).await;
        self.post("withdraw again", format!("/v1/requests/{id}/cancel")).await;
        self.post("withdraw with a body", format!("/v1/requests/{id}/cancel?x")).await;
    }

    async fn limits(&mut self) {
        // what is open from before counts
        self.door.limit(Limits { open: 1, ..WIDE }).await;
        self.submit("one too many", json!({"idempotency_key": "l1", "text": "x"})).await;
        self.submit("a repeat takes no place", json!({"idempotency_key": "a", "text": "one", "json": {"v": 1}})).await;
        self.submit("a conflict comes first", json!({"idempotency_key": "a", "text": "two"})).await;
        self.door.limit(Limits { bytes: 1024, ..WIDE }).await;
        self.submit("above the key's size", json!({"idempotency_key": "l2", "text": "x".repeat(1025)})).await;
        self.submit("at the key's size", json!({"idempotency_key": "l2", "text": "x".repeat(1024)})).await;
        let fits = format!(r#"{{"idempotency_key":"k","text":"{}","json":{{"n":18446744073709551615}}}}"#, "x".repeat(65_510));
        self.call("a repeat above it", "POST", "/v1/requests", &fits).await;
        self.door.limit(Limits { per_minute: 1, ..WIDE }).await;
        self.submit("too fast", json!({"idempotency_key": "l3", "text": "x"})).await;
        self.submit("a repeat is not too fast", json!({"idempotency_key": "l2", "text": "x".repeat(1024)})).await;
        let id = self.request_before().await;
        self.door.limit(Limits { polls: 1, ..WIDE }).await;
        self.get("status, no polls left", format!("/v1/requests/{id}/status")).await;
        self.get("result, no polls left", format!("/v1/requests/{id}/result")).await;
        self.get("queue, no polls left", "/v1/queue".into()).await;
        self.get("message, no polls left", format!("/v1/messages/{NOBODY}")).await;
        self.post("withdrawals do not count", format!("/v1/requests/{id}/cancel")).await;
        self.door.limit(WIDE).await;
        self.door.withdraw(&id).await;
        self.get("queue", "/v1/queue".into()).await;
    }

    /// The door has it, whatever the limits say now.
    async fn request_before(&mut self) -> String {
        self.door.limit(WIDE).await;
        self.request().await
    }

    /// Four calls that have not sent their bodies hold every place of the key.
    async fn busy(&mut self) {
        let mut held = Vec::new();
        let body = r#"{"idempotency_key":"a","text":"one","json":{"v":1}}"#;
        for _ in 0..4 {
            let port = self.door.port();
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.expect("connect");
            let head = format!(
                "POST /v1/requests HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {}\r\n\
                 Connection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                self.door.key, body.len(),
            );
            s.write_all(head.as_bytes()).await.expect("head");
            held.push(s);
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.get("the fifth", "/v1/queue".into()).await;
        for mut s in held {
            s.write_all(body.as_bytes()).await.expect("body");
            let mut said = Vec::new();
            s.read_to_end(&mut said).await.expect("reply");
            self.note("one that waited", &parse(&said).expect("reply"));
        }
        self.get("a place again", "/v1/queue".into()).await;
    }

    async fn modes(&mut self) {
        let (open, answered) = (self.request().await, self.request().await);
        self.door.answer(&answered, Some("Yes."), None).await;
        self.door.mode(Mode::Paused).await;
        self.submit("new while paused", json!({"idempotency_key": "p", "text": "x"})).await;
        self.submit("repeat while paused", json!({"idempotency_key": "a", "text": "one", "json": {"v": 1}})).await;
        self.submit("malformed while paused", json!({})).await;
        self.submit("no name while paused", json!({"idempotency_key": "", "text": "x"})).await;
        self.look(&open).await;
        self.look(&answered).await;
        self.door.mode(Mode::Off).await;
        self.look(&answered).await;
        self.submit("new while off", json!({"idempotency_key": "p", "text": "x"})).await;
        self.submit("malformed while off", json!({})).await;
        self.confirm(NOBODY).await;
        self.post("withdraw while off", format!("/v1/requests/{open}/cancel")).await;
        self.door.mode(Mode::On).await;
        self.look(&open).await;
        self.look(&answered).await;
        self.confirm_all().await;
        self.submit("new again", json!({"idempotency_key": "p", "text": "x"})).await;
    }

    async fn renewal(&mut self) {
        let name = json!({"idempotency_key": "renew", "text": "x"});
        self.submit("before", name.clone()).await;
        let overlap = Duration::from_secs(30);
        let old = self.door.renew(overlap).await;
        self.submit("the new key finds it", name.clone()).await;
        let new = std::mem::replace(&mut self.door.key, old.clone());
        self.submit("the old one too", name.clone()).await;
        self.submit("the old one still submits", json!({"idempotency_key": "late", "text": "x"})).await;
        self.door.pass(overlap + Duration::from_secs(1)).await;
        self.submit("the old one is over", name.clone()).await;
        self.door.key = new;
        self.submit("what the old one sent", json!({"idempotency_key": "late", "text": "x"})).await;
        let old = self.door.renew(Duration::ZERO).await;
        let new = std::mem::replace(&mut self.door.key, old);
        self.get("no overlap", "/v1/queue".into()).await;
        self.door.key = new;
        self.submit("twice renewed", name).await;
    }

    async fn alone(&mut self) {
        let id = self.request().await;
        self.door.alone(true).await;
        self.look(&id).await;
        self.submit("alone", json!({"idempotency_key": "x", "text": "x"})).await;
        self.submit("alone, a repeat", json!({"idempotency_key": "r1", "text": "Hello?"})).await;
        self.submit("alone and malformed", json!({})).await;
        self.confirm(NOBODY).await;
        self.post("withdraw, alone", format!("/v1/requests/{id}/cancel")).await;
        let stranger = [("Authorization", "Bearer mrk_0000000000000000_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")];
        let r = self.door.raw(Call { method: "GET", path: "/v1/queue", headers: &stranger, body: Vec::new() }).await;
        self.note("a stranger learns nothing", &r);
        self.door.alone(false).await;
        self.look(&id).await;
    }

    async fn expiry(&mut self) {
        let hour = Duration::from_secs(3600);
        self.door.keep(hour).await;
        let ids = [self.request().await, self.request().await, self.request().await, self.request().await];
        let [answered, confirmed, discarded, withdrawn] = &ids;
        let first = self.names - 3;
        for id in [answered, confirmed] {
            self.door.answer(id, Some("Five."), None).await;
        }
        let listed = self.listed().await;
        self.confirm(&listed[1]).await;
        self.door.discard(discarded).await;
        self.post("withdraw", format!("/v1/requests/{withdrawn}/cancel")).await;
        self.door.withdraw(withdrawn).await;
        self.door.message(None, Some("m"), None).await;
        let message = self.listed().await.pop().expect("a message");
        self.door.pass(hour + Duration::from_secs(120)).await;
        for (n, id) in (first..).zip(&ids) {
            self.look(id).await;
            let name = format!("r{n}");
            self.submit("repeat, expired", json!({"idempotency_key": name, "text": "Hello?"})).await;
            self.submit("other text, expired", json!({"idempotency_key": name, "text": "Hello!"})).await;
            self.post("withdraw, expired", format!("/v1/requests/{id}/cancel")).await;
        }
        for id in listed.iter().chain([&message]) {
            self.confirm(id).await;
        }
        self.get("message, expired", format!("/v1/messages/{message}")).await;
        self.submit("about an expired one", json!({"idempotency_key": "e", "text": "x", "about": message})).await;
    }

    async fn revocation(&mut self) {
        let id = self.request().await;
        self.door.revoke().await;
        self.look(&id).await;
        self.submit("revoked", json!({"idempotency_key": "x", "text": "x"})).await;
        self.submit("revoked and malformed", json!({})).await;
    }
}
