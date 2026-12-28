//! The bridge's own calls to Microsoft, with a token it fetches for its certificate or secret.

use std::fmt::Write;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::{service, Certificate, Own};
use crate::bridge::Place;
use crate::json::object_bytes;
use crate::net::{Client, Limits, Outcome, Reply, Request};
use crate::store::Private;

const LIMITS: Limits = Limits { connect: Duration::from_secs(20), total: Duration::from_secs(45), reply: 256 << 10 };
/// A message on its way ends well before the 40 s a stop may take.
const POST: Limits = Limits { connect: Duration::from_secs(10), total: Duration::from_secs(30), reply: 64 << 10 };
/// A token is not used in the last minutes of its life.
const SPARE: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Microsoft does not take the secret: the operator's to put right.
    Secret,
    Certificate,
    /// A status that is not a success, and how long to wait if it said.
    Status(u16, Option<Duration>),
    /// No whole answer.
    Net,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fault::Certificate => f.write_str("certificate refused or unavailable"),
            Fault::Secret => f.write_str("client secret refused"),
            Fault::Status(status, _) => write!(f, "HTTP {status}"),
            Fault::Net => f.write_str("no answer"),
        }
    }
}

/// What became of one message.
pub(super) enum Posted {
    /// Whatever it says, except that no token was taken.
    Reply(Reply),
    /// It may have arrived.
    Lost,
    /// Surely not sent. `Status(401)`: a new token was not taken either.
    Not(Fault),
    /// Surely not sent, because the bridge is to stop.
    Stopped,
}

#[derive(Deserialize)]
struct Granted {
    token_type: String,
    access_token: Private,
    expires_in: u64,
}

pub(crate) enum Credential {
    Secret(Private),
    Certificate(Certificate),
}

pub struct Api {
    own: Own,
    login: Client,
    pub(super) service: Client,
    credential: Mutex<Arc<Credential>>,
    held: Mutex<Option<(Private, Instant)>>,
}

impl Api {
    /// `login` and `service` lead to Microsoft's two hosts.
    pub fn new(own: Own, secret: Private, login: Client, service: Client) -> Api {
        Self::with_credential(own, Credential::Secret(secret), login, service)
    }

    pub(crate) fn with_credential(own: Own, credential: Credential, login: Client, service: Client) -> Api {
        Api { own, login, service, credential: Mutex::new(Arc::new(credential)), held: Mutex::default() }
    }

    fn credential(&self) -> Arc<Credential> {
        self.credential.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub(crate) fn certificate_end(&self) -> Option<i64> {
        match &*self.credential() {
            Credential::Certificate(c) => Some(c.ends),
            Credential::Secret(_) => None,
        }
    }

    pub async fn check(&self) -> Result<(), Fault> {
        self.token().await.map(|_| ())
    }

    pub fn renew_secret(&self, secret: Private) {
        let mut now = self.credential.lock().unwrap_or_else(PoisonError::into_inner);
        *now = Arc::new(Credential::Secret(secret));
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// `token` was not taken. One fetched meanwhile stays.
    fn forget(&self, token: &Private) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if held.as_ref().is_some_and(|(t, _)| t == token) { *held = None; }
    }

    async fn token(&self) -> Result<Private, Fault> {
        loop {
            if let Some(told) = self.asked().await { return told; }
        }
    }

    /// `None`: the secret was renewed meanwhile, and the answer is about the old one.
    async fn asked(&self) -> Option<Result<Private, Fault>> {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some((token, _)) = held.filter(|(_, until)| *until > Instant::now()) { return Some(Ok(token)); }
        let asked = Instant::now();
        let credential = self.credential();
        let answer = self.grant(&credential, "api.botframework.com", LIMITS).await;
        let now = self.credential.lock().unwrap_or_else(PoisonError::into_inner);
        if !Arc::ptr_eq(&now, &credential) { return None; }
        Some(answer.map(|g| {
            let until = asked + Duration::from_secs(g.expires_in.min(86_400)).saturating_sub(SPARE);
            *self.held.lock().unwrap_or_else(PoisonError::into_inner) = Some((g.access_token.clone(), until));
            g.access_token
        }))
    }

    /// Never read or fill the chat cache for a file.
    pub(super) async fn file_token(&self, host: &str) -> Result<Private, Fault> {
        let credential = self.credential();
        if !matches!(&*credential, Credential::Certificate(_)) { return Err(Fault::Certificate); }
        // One call under way must finish within the service's stop window.
        let limits = Limits { total: POST.total, ..LIMITS };
        Ok(self.grant(&credential, host, limits).await?.access_token)
    }

    async fn grant(&self, credential: &Credential, host: &str, limits: Limits) -> Result<Granted, Fault> {
        let path = format!("/{}/oauth2/v2.0/token", self.own.tenant);
        let auth = match credential {
            Credential::Secret(secret) => format!("client_secret={}", escaped(secret.expose())),
            Credential::Certificate(c) => {
                let jwt = c.assertion(&self.own.app, &path).ok_or(Fault::Certificate)?;
                format!("client_assertion_type=urn%3Aietf%3Aparams%3Aoauth%3Aclient-assertion-type%3Ajwt-bearer&client_assertion={jwt}")
            }
        };
        let form = format!("grant_type=client_credentials&client_id={}&{auth}&scope=https%3A%2F%2F{host}%2F.default", self.own.app);
        let request = Request::post_as(path, "application/x-www-form-urlencoded", form.into_bytes());
        match granted(self.login.exchange(&request, limits).await) {
            Err(Fault::Secret) if matches!(credential, Credential::Certificate(_)) => Err(Fault::Certificate),
            result => result,
        }
    }

    /// Who is in a chat, as Microsoft writes it. Asked once more with a new token if this one is not taken.
    pub async fn members(&self, place: &Place) -> Result<Vec<u8>, Fault> {
        let base = service(place.service.expose()).ok_or(Fault::Net)?;
        let path = format!("{base}/v3/conversations/{}/members", escaped(place.conversation.expose()));
        for last in [false, true] {
            let token = self.token().await?;
            let request = Request::get(path.as_str()).bearer(token.expose());
            match self.service.exchange(&request, LIMITS).await {
                Outcome::Reply(r) if r.status == 200 => return Ok(r.body),
                Outcome::Reply(r) if r.status == 401 && !last => self.forget(&token),
                Outcome::Reply(r) => return Err(Fault::Status(r.status, r.retry_after)),
                _ => return Err(Fault::Net),
            }
        }
        Err(Fault::Net)
    }

    /// One message to a chat. A refused token sent nothing, so it goes once more with a new one.
    pub(super) async fn post(&self, place: &Place, json: &[u8], stop: impl std::future::Future<Output = ()>) -> Posted {
        let Some(base) = service(place.service.expose()) else { return Posted::Not(Fault::Net) };
        let path = format!("{base}/v3/conversations/{}/activities", escaped(place.conversation.expose()));
        let mut stop = std::pin::pin!(stop);
        for last in [false, true] {
            let token = tokio::select! {
                biased;
                () = &mut stop => return Posted::Stopped,
                token = self.token() => match token {
                    Ok(token) => token,
                    Err(fault) => return Posted::Not(fault),
                },
            };
            match self.service.exchange(&Request::post(path.as_str(), json).bearer(token.expose()), POST).await {
                Outcome::Reply(r) if r.status == 401 => {
                    self.forget(&token);
                    if last { return Posted::Not(Fault::Status(401, None)); }
                }
                Outcome::Reply(r) => return Posted::Reply(r),
                Outcome::MaybeSent(_) => return Posted::Lost,
                Outcome::NotSent(_) => return Posted::Not(Fault::Net),
            }
        }
        Posted::Not(Fault::Net)
    }
}

fn granted(answer: Outcome) -> Result<Granted, Fault> {
    let Outcome::Reply(reply) = answer else { return Err(Fault::Net) };
    match reply.status {
        200 => object_bytes::<Granted>(&reply.body).filter(|g| g.token_type.eq_ignore_ascii_case("bearer")).ok_or(Fault::Net),
        400 | 401 => Err(Fault::Secret),
        status => Err(Fault::Status(status, reply.retry_after)),
    }
}

/// For a form and for one piece of a path.
fn escaped(s: &str) -> String {
    s.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b.into());
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        out
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn nothing_of_an_id_or_a_secret_reaches_the_syntax_around_it() {
        assert_eq!(super::escaped("a:1/../b?c#d&e=f%2F \u{e4}~x_-."), "a%3A1%2F..%2Fb%3Fc%23d%26e%3Df%252F%20%C3%A4~x_-.");
    }
}
