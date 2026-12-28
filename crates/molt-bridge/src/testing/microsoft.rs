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

pub const FILE: &[u8] = b"turquoise bytes";
pub const DOWNLOAD: &str = "https://example-my.sharepoint.com/file/200?tempauth=ochre-marker";

pub fn document(url: &str) -> Value {
    json!({"contentType": "application/vnd.microsoft.teams.file.download.info", "name": "parcel.txt",
        "contentUrl": DOWNLOAD, "content": {"downloadUrl": url, "size": FILE.len(), "mimeType": "text/plain"}})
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
    /// What becomes of the next messages to a chat, in this order; without one it is taken.
    pub posts: std::collections::VecDeque<Post>,
    /// The chat's path and the message, as often as it came with a token that counts.
    pub posted: Vec<(String, Value)>,
    /// Messages in the chats.
    pub shown: usize,
    /// `Retry-After` of member details that are refused.
    pub wait: Option<u64>,
    /// No key list.
    pub keyless: bool,
    /// Paths that end so are answered this late.
    pub slow: (&'static str, std::time::Duration),
    /// Every line of a request it got, with the bearer or the form.
    pub seen: Vec<String>,
    tokens: usize,
    /// Registered PKCS#1 public key and certificate thumbprint.
    pub certificate: Option<(Vec<u8>, String)>,
    pub assertions: std::collections::BTreeSet<String>,
    pub file_host: Option<String>,
}

pub enum Post {
    /// Status, `Retry-After` and body. Shown in the chat with 200 and 201.
    Say(u16, Option<u64>, String),
    /// Shown in the chat, and the connection ends without an answer.
    Cut,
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

fn assertion(s: &mut State, body: &str, path: &str) -> Option<String> {
    use jsonwebtoken::{decode, DecodingKey, Validation};
    let (public, thumb) = s.certificate.as_ref()?;
    let prefix = format!("grant_type=client_credentials&client_id={APP}&client_assertion_type=urn%3Aietf%3Aparams%3Aoauth%3Aclient-assertion-type%3Ajwt-bearer&client_assertion=");
    let (jwt, scope) = body.strip_prefix(&prefix)?.split_once("&scope=https%3A%2F%2F")?;
    let host = scope.strip_suffix("%2F.default")?;
    let mut v = Validation::new(Algorithm::PS256);
    let audience = format!("https://login.microsoftonline.com{path}");
    v.set_audience(&[&audience]);
    v.validate_nbf = true;
    v.leeway = 0;
    let token = decode::<Value>(jwt, &DecodingKey::from_rsa_der(public), &v).ok()?;
    let c = token.claims;
    let (now, start, end) = (crate::store::unix_now(), c["nbf"].as_i64()?, c["exp"].as_i64()?);
    let id = c["jti"].as_str()?;
    if token.header.x5t_s256.as_ref() != Some(thumb) || token.header.typ.as_deref() != Some("JWT")
        || c["iss"] != APP || c["sub"] != APP || c["aud"] != audience || start < now - 60 || end - start > 600
        || id.len() < 32 || !s.assertions.insert(id.into()) { return None; }
    match host {
        "api.botframework.com" => {
            s.tokens += 1;
            Some(format!("access-{}", s.tokens))
        }
        h if Some(h) == s.file_host.as_deref() => Some("for-file".into()),
        _ => None,
    }
}

async fn answer(state: Arc<Mutex<State>>, request: Request<Incoming>) -> Result<Response<Full<Bytes>>, std::io::Error> {
    let (head, body) = request.into_parts();
    let body = String::from_utf8(body.collect().await.map_err(std::io::Error::other)?.to_bytes().to_vec()).unwrap_or_default();
    let bearer = head.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
    let path = head.uri.path();
    let slow = {
        let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
        s.seen.push(format!("{} {} {bearer}{body}", head.method, head.uri));
        s.slow
    };
    if path.ends_with(slow.0) { tokio::time::sleep(slow.1).await; }
    let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(status) = path.strip_prefix("/file/").and_then(|n| n.parse::<u16>().ok()) {
        let wanted = if s.certificate.is_some() { "Bearer for-file" } else { "" };
        let status = if bearer == wanted { status } else { 401 };
        let mut r = Response::builder().status(status);
        if status == 302 { r = r.header(header::LOCATION, DOWNLOAD); }
        return Ok(r.body(Full::from(Bytes::from_static(FILE))).expect("file"));
    }
    let counts = bearer == format!("Bearer access-{}", s.tokens);
    if let Some(chat) = path.strip_prefix("/amer/v3/conversations/").and_then(|p| p.strip_suffix("/activities")).filter(|_| counts) {
        s.posted.push((chat.to_owned(), serde_json::from_str(&body).expect("json")));
        let next = s.posts.pop_front();
        let shown = matches!(next, None | Some(Post::Cut | Post::Say(200 | 201, ..)));
        s.shown += usize::from(shown);
        let (status, wait, body) = match next {
            Some(Post::Cut) => return Err(std::io::Error::other("cut")),
            Some(Post::Say(status, wait, body)) => (status, wait, body),
            None => (201, None, json!({"id": format!("16000000{:05}", s.posted.len())}).to_string()),
        };
        let mut r = Response::builder().status(status).header(header::CONTENT_TYPE, "application/json");
        if let Some(wait) = wait { r = r.header(header::RETRY_AFTER, wait); }
        return Ok(r.body(Full::from(body)).expect("reply"));
    }
    let (status, reply) = if path == "/v1/.well-known/keys" {
        let row = |i: usize, kid: &str, ends: &[&str]| json!({"kty": "RSA", "use": "sig", "kid": kid, "x5t": kid, "n": pairs()[i].n, "e": "AQAB", "endorsements": ends});
        if s.keyless { (503, json!({})) } else { (200, json!({"keys": [row(0, KEY, &["msteams"]), row(1, OTHER, &["telephony"])]})) }
    } else if path == format!("/{TENANT}/oauth2/v2.0/token") {
        let form = format!("grant_type=client_credentials&client_id={APP}&client_secret=a%20secret%20with%20%2B%26%3D%20in%20it&scope=https%3A%2F%2Fapi.botframework.com%2F.default");
        let token = if s.certificate.is_some() {
            assertion(&mut s, &body, path)
        } else {
            s.tokens += 1;
            (body == form).then(|| format!("access-{}", s.tokens))
        };
        match token {
            Some(t) => (200, json!({"token_type": "Bearer", "expires_in": 3599, "access_token": t})),
            None => (401, json!({"error": "invalid_client"})),
        }
    } else if path.starts_with("/amer/v3/conversations/") && path.ends_with("/members") {
        if !counts {
            (401, json!({}))
        } else if s.members.len() > 1 {
            s.members.remove(0)
        } else {
            s.members.first().cloned().unwrap_or((500, json!({})))
        }
    } else {
        // a message without a token that counts, or nothing it knows
        (if path.ends_with("/activities") { 401 } else { 404 }, json!({}))
    };
    let mut r = Response::builder().status(status).header(header::CONTENT_TYPE, "application/json");
    if let (Some(wait), true) = (s.wait, status != 200) { r = r.header(header::RETRY_AFTER, wait); }
    Ok(r.body(Full::from(reply.to_string())).expect("reply"))
}
