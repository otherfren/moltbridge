//! A file reference is a short-lived capability. Only the original download address may be used.

use std::time::Duration;

use http::Uri;
use serde_json::Value;

use crate::bridge::Carried;
use crate::flow::bridge::Got;
use crate::net::{Client, Kind, Limits, Outcome, Request};
use crate::store::Private;

pub(super) const INFO: &str = "application/vnd.microsoft.teams.file.download.info";
const LIMITS: Limits = Limits { connect: Duration::from_secs(10), total: Duration::from_secs(30), reply: 64 << 10 };

pub(super) fn document(a: &Value, id: u64) -> Carried {
    let content = &a["content"];
    let name = a["name"].as_str().filter(|n| (1..=256).contains(&n.len()) && !n.chars().any(char::is_control))
        .map(Private::new).unwrap_or_else(|| Private::new(format!("document-{id}")));
    let mime = content["mimeType"].as_str().filter(|m| m.len() <= 256 && m.contains('/') && m.bytes().all(|b| b.is_ascii_graphic()))
        .unwrap_or("application/octet-stream");
    // A bad reference still goes through the usual refusal path. Never keep a display link as a fallback.
    let source = match content["downloadUrl"].as_str().filter(|s| target(s).is_some()) {
        Some(url) => (Private::new(url), content["size"].as_u64()),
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

pub(super) async fn download(service: &Client, url: &str, max: u64) -> Got {
    let Some(uri) = target(url) else { return Got::Never("refused") };
    let (Some(host), Some(path)) = (uri.host(), uri.path_and_query()) else { return Got::Never("refused") };
    let Ok(client) = service.for_download(&format!("https://{host}")) else { return Got::Never("refused") };
    let request = Request::get(path.as_str()).whole(max.min(crate::bridge::FILE_IN_MAX) as usize);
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
