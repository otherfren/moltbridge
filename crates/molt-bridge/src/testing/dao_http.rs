//! A `FakeDao` behind the bridge calls over HTTP, as `tests/bridge_calls_v1.json` shows them.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use http::request::Parts;
use http::{header, Method, Request, Response};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};

use super::dao::FakeDao;
use crate::bridge::{decode, *};
use crate::store::Private;
use BridgeRefusal as No;

const EVENTS_BYTES: usize = 4 << 20;
const OTHER_BYTES: usize = 256 << 10;

pub struct FakeDaoServer {
    addr: SocketAddr,
    server: JoinHandle<()>,
}

impl Drop for FakeDaoServer {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl FakeDaoServer {
    pub async fn start(dao: Arc<FakeDao>) -> FakeDaoServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("address");
        FakeDaoServer { addr, server: tokio::spawn(serve(listener, dao)) }
    }

    pub fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }
}

async fn serve(listener: TcpListener, dao: Arc<FakeDao>) {
    // dropped with this task, and every connection with it
    let mut open = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        let dao = dao.clone();
        open.spawn(async move {
            let service = service_fn(move |r| answer(dao.clone(), r));
            let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
        });
    }
}

type Reply = Result<Response<Full<Bytes>>, io::Error>;

async fn answer(dao: Arc<FakeDao>, request: Request<Incoming>) -> Reply {
    let (head, body) = request.into_parts();
    let key = head.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
    let file = head.uri.path().strip_prefix("/v1/bridge/actions/").and_then(|rest| rest.split_once("/files/"));
    if let (true, Some((action, sha256)), true) = (key.is_some_and(|k| dao.takes(k)), file, head.method == Method::GET) {
        return match dao.file(action, sha256, u64::MAX).await {
            // the connection ends after a file
            Ok(bytes) => Ok(Response::builder().status(200).header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CONNECTION, "close").body(Full::from(bytes)).expect("reply")),
            Err(Error::Refused(no)) => refuse(&no),
            Err(Error::NotSent | Error::MaybeSent) => Err(io::ErrorKind::ConnectionAborted.into()),
        };
    }
    if head.uri.path() == "/v1/files" && head.method == Method::POST && key.is_some_and(|k| dao.takes(k)) {
        return match upload(&dao, &head, body).await {
            Ok(body) => reply(201, None, &body),
            Err(Error::Refused(no)) => refuse(&no),
            Err(Error::NotSent | Error::MaybeSent) => Err(io::ErrorKind::ConnectionAborted.into()),
        };
    }
    match call(&dao, &head, body).await {
        Ok(body) => reply(200, None, &body),
        Err(Error::Refused(no)) => refuse(&no),
        // an error from the service closes the connection without a reply
        Err(Error::NotSent | Error::MaybeSent) => Err(io::ErrorKind::ConnectionAborted.into()),
    }
}

fn reply(status: u16, retry_after: Option<u64>, body: &Value) -> Reply {
    let mut r = Response::builder().status(status).header(header::CONTENT_TYPE, "application/json");
    if let Some(secs) = retry_after {
        r = r.header(header::RETRY_AFTER, secs);
    }
    Ok(r.body(Full::from(body.to_string())).expect("reply"))
}

/// Status, wait and message of a word are those of its example.
fn refuse(no: &No) -> Reply {
    if let No::Other { status } = no {
        return reply(*status, None, &json!({"error": "other", "message": "other"}));
    }
    let examples: Value = serde_json::from_str(include_str!("../../tests/bridge_calls_v1.json")).expect("examples");
    let all = examples["refusals"].as_array().expect("refusals");
    let example = all.iter().find(|r| r["body"]["error"] == no.to_string()).expect("a refusal of the contract");
    let mut body = example["body"].clone();
    match no {
        No::Malformed { why } => body["message"] = json!(why.expose()),
        No::WrongGen { gen } => body["gen"] = json!(gen),
        No::PartBefore { part } => body["part"] = json!(part),
        No::Stopped { stop: s } => body["stop"] = stop(Some(*s)),
        _ => {}
    }
    let status = example["status"].as_u64().and_then(|s| s.try_into().ok()).expect("status");
    reply(status, example["retry_after"].as_u64(), &body)
}

/// What the node answers to a request it cannot read.
fn bad() -> Error {
    Error::Refused(No::BadRequest)
}

/// The values of `names` in the query, which may hold no other.
fn query<const N: usize>(head: &Parts, names: [&str; N]) -> Result<[Option<String>; N], Error> {
    let mut out = [const { None }; N];
    for pair in head.uri.query().unwrap_or_default().split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').ok_or_else(bad)?;
        let i = names.iter().position(|n| *n == name).ok_or_else(bad)?;
        if out[i].replace(value.to_owned()).is_some() {
            return Err(bad());
        }
    }
    Ok(out)
}

async fn read<T: DeserializeOwned>(head: &Parts, body: Incoming, max: usize) -> Result<T, Error> {
    if head.headers.get(header::CONTENT_TYPE).is_none_or(|v| v != "application/json") {
        return Err(Error::Refused(No::BadRequest));
    }
    let all = match Limited::new(body, max).collect().await {
        Ok(all) => all.to_bytes(),
        Err(e) if e.is::<LengthLimitError>() => return Err(Error::Refused(No::TooLarge)),
        Err(_) => return Err(Error::MaybeSent),
    };
    serde_json::from_slice(&all).map_err(|_| bad())
}

/// `POST /v1/files`: the bytes as the body, with their length.
async fn upload(dao: &FakeDao, head: &Parts, body: Incoming) -> Result<Value, Error> {
    if head.headers.get(header::CONTENT_LENGTH).is_none() {
        return Err(Error::Refused(No::Other { status: 411 }));
    }
    let max = usize::try_from(dao.files_max().await?).unwrap_or(usize::MAX);
    let all = match Limited::new(body, max).collect().await {
        Ok(all) => all.to_bytes(),
        Err(e) if e.is::<LengthLimitError>() => return Err(Error::Refused(No::TooLarge)),
        Err(_) => return Err(Error::MaybeSent),
    };
    let sha256 = crate::store::hex(&<sha2::Sha256 as sha2::Digest>::digest(&all));
    dao.upload(all.to_vec()).await?;
    Ok(json!({"sha256": sha256, "size": all.len()}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Said<T> {
    pk: String,
    said: T,
    sig: String,
}

impl<T> From<Said<T>> for ByMachine<T> {
    fn from(m: Said<T>) -> Self {
        ByMachine { said: m.said, pk: m.pk, sig: m.sig }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Events {
    events: Vec<Said<Event>>,
}

async fn call(dao: &FakeDao, head: &Parts, body: Incoming) -> Result<Value, Error> {
    let key = head.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
    if !key.is_some_and(|k| dao.takes(k)) {
        return Err(Error::Refused(No::InvalidKey));
    }
    let path = head.uri.path();
    let get = head.method == Method::GET;
    if !get && head.method != Method::POST {
        return Err(Error::Refused(No::BadRequest));
    }
    let bot = |b: Option<String>| b.ok_or_else(bad);
    Ok(match (get, path) {
        (true, "/v1/capabilities") => json!({
            "schema_version": 1, "scope": "local_node", "consulate": "active", "bridge_protocols": [PROTOCOL],
            "files": {"accepted": true, "max_bytes": dao.files_max().await?, "max_files": 8},
            "text_precheck": {"supported": true, "configured": true, "withholding_enforced": true, "last_observed_run": "ok"},
        }),
        (true, "/v1/bridge/bots") => {
            let [] = query(head, [])?;
            bots(&dao.bots().await?)
        }
        (true, "/v1/bridge/customers") => {
            let [b, after] = query(head, ["bot", "after"])?;
            let after = after.unwrap_or_default();
            if !after.is_empty() && decode::<8>(&after).is_none() {
                return Err(bad());
            }
            customers(&dao.customers(&bot(b)?, &after).await?)
        }
        (true, "/v1/bridge/actions") => {
            let [b, after] = query(head, ["bot", "after"])?;
            actions(&dao.actions(&bot(b)?, after.as_deref()).await?)
        }
        (false, "/v1/bridge/contacts") => match dao.contact(read::<Said<_>>(head, body, OTHER_BYTES).await?.into()).await? {
            ContactResult::Stored => json!({"result": "stored"}),
            ContactResult::Outdated { at_ms } => json!({"result": "outdated", "at_ms": at_ms}),
        },
        (false, "/v1/bridge/redemptions") => match dao.redeem(read::<Said<_>>(head, body, OTHER_BYTES).await?.into()).await? {
            AdmissionState::Admitted { generation } => json!({"state": "admitted", "generation": generation}),
            other => json!({"state": word(&other)}),
        },
        (false, "/v1/bridge/events") => {
            let all: Events = read(head, body, EVENTS_BYTES).await?;
            let told = dao.events(all.events.into_iter().map(Into::into).collect()).await?;
            json!({"results": told.iter().map(result).collect::<Vec<_>>()})
        }
        (false, "/v1/bridge/receipts") => {
            let told = dao.report(read::<Said<_>>(head, body, OTHER_BYTES).await?.into()).await?;
            json!({"result": word(&told.result), "stop": stop(told.stop)})
        }
        (true, _) => {
            let id = path.strip_prefix("/v1/bridge/actions/").ok_or(Error::Refused(No::NotFound))?;
            view(&dao.action(id).await?)
        }
        _ => return Err(Error::Refused(No::NotFound)),
    })
}

/// The contract's word for a variant: `WrongCode` is `wrong_code`.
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

fn open(p: &Option<Private>) -> Value {
    json!(p.as_ref().map(Private::expose))
}

fn result(r: &EventResult) -> Value {
    match r {
        EventResult::Limit { retry_after } => json!({"result": "limit", "retry_after": retry_after}),
        EventResult::Held { until } => json!({"result": "held", "until": until}),
        other => json!({"result": word(other)}),
    }
}

fn bots(b: &Bots) -> Value {
    let bots = b.bots.iter().map(|b| {
        let invites = b.invites.iter().map(|i| json!({"invite": i.invite, "code": i.code.expose(), "until": i.until}));
        json!({
            "bot": b.bot, "provider": b.provider, "account": b.account, "pk": b.pk, "state": word(&b.state),
            "secret": open(&b.secret), "invites": invites.collect::<Vec<_>>(),
        })
    });
    json!({
        "republic": b.rid, "polls_per_min": b.polls_per_min, "checks_per_min": b.checks_per_min,
        "bots": bots.collect::<Vec<_>>(),
    })
}

fn customers(page: &Page<CustomerRow>) -> Value {
    let rows = page.iter().map(|c| json!({
        "customer": c.customer, "context_id": c.context_id, "context": open(&c.context), "generation": c.generation,
        "state": word(&c.state), "held_until": c.held_until,
    }));
    json!({"customers": rows.collect::<Vec<_>>(), "next": page.next})
}

fn actions(page: &Page<ActionRow>) -> Value {
    let rows = page.iter().map(|a| json!({
        "action": a.action, "customer": a.customer, "state": word(&a.state), "stop": stop(a.stop), "answers": a.answers,
        "machine": a.machine,
    }));
    json!({"actions": rows.collect::<Vec<_>>(), "next": page.next})
}

fn view(v: &ActionView) -> Value {
    let results: Map<String, Value> = v.results.iter().map(|(part, r)| (part.to_string(), match r {
        PartResult::Accepted { reference } => json!({"result": "accepted", "reference": reference}),
        PartResult::Refused { reason } => json!({"result": "refused", "reason": reason.expose()}),
        PartResult::Uncertain { reason } => json!({"result": "uncertain", "reason": reason.expose()}),
    })).collect();
    json!({
        "action": v.action, "bot": v.bot, "customer": v.customer, "gen": v.gen, "state": word(&v.state), "until": v.until,
        "stop": stop(v.stop), "next": v.next, "parts": v.parts, "results": results, "contradicted": v.contradicted,
        "text": open(&v.text), "files": v.files, "answers": v.answers,
        "begun": v.begun.as_ref().map(|b| json!({"machine": b.machine, "at": b.at})),
        "machine": v.machine.clone().flatten(),
    })
}
