//! A file reference is a short-lived capability. Only the original download address may be used.

use std::time::Duration;

use http::Uri;
use serde_json::Value;

use super::{Api, Fault};
use crate::bridge::Carried;
use crate::flow::bridge::Got;
use crate::net::{Kind, Limits, Outcome, Request};
use crate::store::Private;

pub(super) const INFO: &str = "application/vnd.microsoft.teams.file.download.info";
const LIMITS: Limits = Limits { connect: Duration::from_secs(10), total: Duration::from_secs(30), reply: 64 << 10 };

pub(super) fn document(a: &Value, id: u64, tenant: &str) -> Carried {
    let content = &a["content"];
    let name = a["name"].as_str().filter(|n| (1..=256).contains(&n.len()) && !n.chars().any(char::is_control))
        .map(Private::new).unwrap_or_else(|| Private::new(format!("document-{id}")));
    let mime = content["mimeType"].as_str().filter(|m| m.len() <= 256 && m.contains('/') && m.bytes().all(|b| b.is_ascii_graphic()))
        .unwrap_or("application/octet-stream");
    // A bad reference still goes through the usual refusal path. Never keep a display link as a fallback.
    let reference = content["downloadUrl"].as_str().filter(|s| target(s).is_some()).and_then(|url| {
        match content.get("tenantId") {
            // Only a checked attachment may trigger a grant, even after restart. Old URLs carry no proof.
            Some(Value::String(id)) if id.eq_ignore_ascii_case(tenant) => {
                let (_, address) = url.split_once("://")?;
                Some(Private::new(format!("home://{address}")))
            }
            None => Some(Private::new(url)),
            _ => None,
        }
    });
    let source = match reference {
        Some(url) => (url, content["size"].as_u64()),
        None => (Private::new("refused"), None),
    };
    Carried { sources: vec![source], name, mime: Private::new(mime) }
}

/// Compare the whole authority, including anything that could be user info or a port.
fn target(url: &str) -> Option<Uri> {
    if url.len() > 8192 || url.contains(['#', '\\']) || !url.bytes().all(|b| b.is_ascii_graphic()) { return None; }
    let uri: Uri = url.parse().ok()?;
    let host = uri.authority()?.as_str().to_ascii_lowercase();
    let label = host.strip_suffix(".sharepoint.com")?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    let valid = uri.scheme_str() == Some("https") && (1..=63).contains(&label.len())
        && !label.starts_with('-') && !label.ends_with('-') && label.bytes().all(plain)
        && uri.path().starts_with('/') && !uri.path().starts_with("//");
    valid.then_some(uri)
}

pub(super) async fn download(api: &Api, reference: &str, max: u64, stopped: &dyn Fn() -> bool) -> Got {
    let home = reference.strip_prefix("home://");
    let url = home.map(|rest| format!("https://{rest}"));
    let Some(uri) = target(url.as_deref().unwrap_or(reference)) else { return Got::Never("refused") };
    let (Some(host), Some(path)) = (uri.host(), uri.path_and_query()) else { return Got::Never("refused") };
    let Ok(client) = api.service.for_download(&format!("https://{host}")) else { return Got::Never("refused") };
    let mut request = Request::get(path.as_str()).whole(max.min(crate::bridge::FILE_IN_MAX) as usize);
    if api.certificate_end().is_some() {
        if home.is_none() { return Got::Never("refused"); }
        match api.file_token(host).await {
            Ok(token) => request = request.bearer(token.expose()),
            Err(Fault::Net) => return Got::NotNow { wait: 5 },
            Err(Fault::Status(408 | 429 | 500..=599, wait)) => {
                return Got::NotNow { wait: wait.map_or(5, |w| w.as_secs().clamp(1, 3600)) };
            }
            Err(_) => return Got::Never("refused"),
        }
    } else if !uri.query().is_some_and(|q| q.split('&').any(|p| p.strip_prefix("tempauth=").is_some_and(|v| !v.is_empty()))) {
        return Got::Never("refused - certificate missing");
    }
    if stopped() { return Got::NotNow { wait: 0 }; }
    match client.exchange(&request, LIMITS).await {
        Outcome::Reply(r) => match r.status {
            200 => Got::Bytes(r.body),
            401 | 403 | 404 | 410 => Got::Never("gone"),
            408 | 429 | 500..=599 => Got::NotNow { wait: r.retry_after.map_or(5, |w| w.as_secs().clamp(1, 3600)) },
            _ => Got::Never("refused"),
        },
        Outcome::MaybeSent(e) | Outcome::NotSent(e) => match e.kind {
            Kind::TooLarge => Got::Never("too large"),
            Kind::Origin | Kind::Request | Kind::Certificate => Got::Never("refused"),
            _ => Got::NotNow { wait: 5 },
        },
    }
}
