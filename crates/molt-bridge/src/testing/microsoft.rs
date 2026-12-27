//! Microsoft on loopback: its key list, the bot's access tokens, the member details, and calls it signs.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use http::{header, Request, Response};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::pkcs8::EncodePublicKey;
use rsa::traits::PublicKeyParts;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};

pub const TENANT: &str = "11111111-2222-4333-8444-555555555555";
pub const APP: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
pub const SERVICE: &str = "https://smba.trafficmanager.net/amer/";
pub const SECRET: &str = "a secret with +&= in it";
/// Its key ids: signs for Teams; signs for other channels only.
pub const KEY: &str = "teams-key";
pub const OTHER: &str = "telephony-key";

/// Two keys, made once a process.
pub struct Pair {
    pub private: EncodingKey,
    pub public_der: Vec<u8>,
    n: String,
}

pub fn pairs() -> &'static [Pair; 2] {
    static PAIRS: OnceLock<[Pair; 2]> = OnceLock::new();
    PAIRS.get_or_init(|| [(); 2].map(|()| {
        let key = rsa::PrivateKey::new(&mut crate::email::Os, 2048).expect("key");
        let n = key.n().to_be_bytes();
        Pair {
            private: EncodingKey::from_rsa_der(key.to_pkcs1_der().expect("private").as_bytes()),
            public_der: key.to_public_key().to_public_key_der().expect("public").as_bytes().to_vec(),
            n: base64url(&n),
        }
    }))
}

pub fn base64url(bytes: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    bytes.chunks(3).flat_map(|c| {
        let n = c.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - c.len()));
        (0..=c.len()).map(move |i| char::from(SET[(n >> (18 - 6 * i)) as usize & 63]))
    }).collect()
}

/// What a genuine call's token says now.
pub fn claims() -> Value {
    let now = crate::store::unix_now();
    json!({"iss": "https://api.botframework.com", "aud": APP, "nbf": now - 5, "exp": now + 3600, "serviceurl": SERVICE})
}

pub fn signed(claims: &Value, kid: &str, key: &EncodingKey) -> String {
    let head = Header { kid: Some(kid.into()), ..Header::new(Algorithm::RS256) };
    encode(&head, claims, key).expect("token")
}

pub fn token() -> String {
    signed(&claims(), KEY, &pairs()[0].private)
}

/// A call of person `who`, whose message has the number `id`; `more` replaces whole fields.
pub fn activity(who: u8, id: u64, more: Value) -> Value {
    let mut v = json!({
        "type": "message", "id": id.to_string(), "timestamp": "2023-01-01T00:00:01.5Z", "serviceUrl": SERVICE, "channelId": "msteams",
        "from": {"id": "29:1abc", "name": "Ada Example", "aadObjectId": person(who)},
        "conversation": {"conversationType": "personal", "id": format!("a:{who}")},
        "recipient": {"id": format!("28:{APP}"), "name": "Bot"}, "channelData": {"tenant": {"id": TENANT}},
    });
    v.as_object_mut().expect("object").extend(more.as_object().expect("object").clone());
    v
}

pub fn person(who: u8) -> String {
    format!("99999999-8888-4777-8666-5555555555{who:02}")
}

pub fn colleague(who: u8) -> Value {
    json!([{"id": "29:1abc", "objectId": person(who), "name": "Ada Example", "email": "ada@example.org", "userPrincipalName": "ada@example.org"}])
}

pub fn guest(who: u8) -> Value {
    json!([{"id": "29:1abc", "objectId": person(who), "name": "Eve", "userPrincipalName": "eve_mail.example#EXT#@corp.example.org"}])
}

#[derive(Default)]
pub struct State {
    /// Status and body of the next member details; the last one stays.
    pub members: Vec<(u16, Value)>,
    /// `Retry-After` of member details that are refused.
    pub wait: Option<u64>,
    /// No key list.
    pub keyless: bool,
    /// Paths that end so are answered this late.
    pub slow: (&'static str, std::time::Duration),
    /// Every line of a request it got, with the bearer or the form.
    pub seen: Vec<String>,
    tokens: usize,
}

pub struct Microsoft {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    server: JoinHandle<()>,
}

impl Drop for Microsoft {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Microsoft {
    pub async fn start() -> Microsoft {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let (addr, state) = (listener.local_addr().expect("address"), Arc::new(Mutex::new(State::default())));
        let served = state.clone();
        let server = tokio::spawn(async move {
            let mut open = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                let state = served.clone();
                open.spawn(async move {
                    let service = service_fn(move |r| answer(state.clone(), r));
                    let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
                });
            }
        });
        Microsoft { addr, state, server }
    }

    pub fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn members(&self, answers: &[(u16, Value)]) {
        self.state().members = answers.to_vec();
    }

    /// Requests whose line begins so.
    pub fn count(&self, line: &str) -> usize {
        self.state().seen.iter().filter(|s| s.starts_with(line)).count()
    }
}

async fn answer(state: Arc<Mutex<State>>, request: Request<Incoming>) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let (head, body) = request.into_parts();
    let body = String::from_utf8(body.collect().await?.to_bytes().to_vec()).unwrap_or_default();
    let bearer = head.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
    let path = head.uri.path();
    let slow = {
        let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
        s.seen.push(format!("{} {} {bearer}{body}", head.method, head.uri));
        s.slow
    };
    if path.ends_with(slow.0) { tokio::time::sleep(slow.1).await; }
    let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
    let (status, reply) = if path == "/v1/.well-known/keys" {
        let row = |i: usize, kid: &str, ends: &[&str]| json!({"kty": "RSA", "use": "sig", "kid": kid, "x5t": kid, "n": pairs()[i].n, "e": "AQAB", "endorsements": ends});
        if s.keyless { (503, json!({})) } else { (200, json!({"keys": [row(0, KEY, &["msteams"]), row(1, OTHER, &["telephony"])]})) }
    } else if path == format!("/{TENANT}/oauth2/v2.0/token") {
        let form = format!("grant_type=client_credentials&client_id={APP}&client_secret=a%20secret%20with%20%2B%26%3D%20in%20it&scope=https%3A%2F%2Fapi.botframework.com%2F.default");
        s.tokens += 1;
        if body == form { (200, json!({"token_type": "Bearer", "expires_in": 3599, "access_token": format!("access-{}", s.tokens)})) } else { (401, json!({"error": "invalid_client"})) }
    } else if path.starts_with("/amer/v3/conversations/") && path.ends_with("/members") {
        if bearer != format!("Bearer access-{}", s.tokens) {
            (401, json!({}))
        } else if s.members.len() > 1 {
            s.members.remove(0)
        } else {
            s.members.first().cloned().unwrap_or((500, json!({})))
        }
    } else {
        (404, json!({}))
    };
    let mut r = Response::builder().status(status).header(header::CONTENT_TYPE, "application/json");
    if let (Some(wait), true) = (s.wait, status != 200) { r = r.header(header::RETRY_AFTER, wait); }
    Ok(r.body(Full::from(reply.to_string())).expect("reply"))
}
