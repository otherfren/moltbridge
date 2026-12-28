//! One call of Microsoft as a step for the store.

use serde_json::Value;
use sha2::{Digest, Sha256};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::{files, SERVICE_AT};
use crate::bridge::{decode, is_guid, Carried, Inbound, InboundOp, Incoming, Place};
use crate::html;
use crate::json::object_bytes;
use crate::store::{hex, Private};

/// Bytes of text the DAO takes of one event.
const TEXT_MAX: usize = 65_536;
/// Stands before the second version of a text whose two versions differ.
pub const DIFFERS: &str = "[Teams also sent this as plain text, and it differs:]";
/// Before that line where the customer wrote it.
const THEIRS: &str = "[Written by the customer:] ";

/// The bot's organisation and app, both in lower case.
#[derive(Clone, Debug)]
pub struct Own {
    pub tenant: String,
    pub app: String,
}

impl Own {
    /// `<tenant id>/<app id>`, as the DAO names the bot.
    pub fn of(account: &str) -> Option<Own> {
        let (tenant, app) = account.split_once('/')?;
        (is_guid(tenant) && is_guid(app)).then(|| Own { tenant: tenant.into(), app: app.into() })
    }

    /// As the DAO votes it.
    pub fn account(&self) -> String {
        format!("{}/{}", self.tenant, self.app)
    }
}

pub enum Read {
    Step(Inbound),
    /// Genuine and for this bot, with nothing in it for the DAO.
    Nothing,
    Refused(Refusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not what the token vouches for, or not a call of Teams.
    Token,
    /// Genuine, but of another organisation, a group, or nobody with an account.
    Tenant,
}

/// The path under `SERVICE_AT`, without a slash at its end. Nothing but plain characters, so that no parser reads another host.
pub fn service(url: &str) -> Option<&str> {
    let path = url.strip_prefix(SERVICE_AT)?;
    let plain = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'-' | b'_' | b'.');
    let fits = path.len() <= 200 && (path.is_empty() || path.starts_with('/')) && path.bytes().all(plain)
        && !path.contains("//") && !path.contains("..");
    fits.then(|| path.strip_suffix('/').unwrap_or(path))
}

/// `vouched`: the address the token was made for.
pub fn read(body: &[u8], vouched: &str, own: &Own) -> Read {
    let Some(v) = object_bytes::<serde_json::Map<String, Value>>(body).map(Value::Object) else {
        return Read::Refused(Refusal::Token);
    };
    let s = |path: &str| v.pointer(path).and_then(Value::as_str);
    let url = s("/serviceUrl").filter(|url| *url == vouched && service(url).is_some());
    let bot = s("/recipient/id").and_then(|id| id.strip_prefix("28:"));
    let (Some(url), Some("msteams"), true) = (url, s("/channelId"), bot.is_some_and(|id| id.eq_ignore_ascii_case(&own.app))) else {
        return Read::Refused(Refusal::Token);
    };
    let home = |tenant: &str| tenant.eq_ignore_ascii_case(&own.tenant);
    let person = s("/from/aadObjectId").map(str::to_ascii_lowercase).filter(|id| is_guid(id));
    let (Some(person), Some("personal"), true, true) = (person, s("/conversation/conversationType"),
        s("/channelData/tenant/id").is_some_and(home), s("/conversation/tenantId").is_none_or(home)) else {
        return Read::Refused(Refusal::Tenant);
    };
    let conversation = s("/conversation/id").filter(|id| (1..=1024).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic()));
    let Some(conversation) = conversation else { return Read::Nothing };
    let ms = s("/timestamp").and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok())
        .and_then(|t| u64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok()).filter(|ms| *ms > 0);
    let Some((event, ms, what)) = ops(&v, ms, &own.tenant) else { return Read::Nothing };
    let place = Place { conversation: Private::new(conversation), service: Private::new(url) };
    Read::Step(Inbound {
        // two people's messages can have the same number, and a call can name another chat with the same one;
        // hashed, as it is kept of those who are refused too
        id: hex(&Sha256::digest(format!("{person}/{event}/{conversation}"))),
        context: Private::new(format!("{}/{person}", own.tenant)),
        at: ms / 1000,
        // a time to come would outlast every later one
        contact_ms: ms.min(crate::store::unix_now().max(0) as u64 * 1000 + 999),
        ops: std::iter::once(InboundOp::Place(place)).chain(what).collect(),
    })
}

/// Its id among those of its person, its time, and what it is.
fn ops(v: &Value, ms: Option<u64>, tenant: &str) -> Option<(String, u64, Vec<InboundOp>)> {
    let s = |path: &str| v.pointer(path).and_then(Value::as_str);
    let kind = s("/type")?;
    if kind == "installationUpdate" {
        let ms = ms?;
        return match s("/action")? {
            "remove" => Some((format!("remove:{ms}"), ms, vec![InboundOp::Left])),
            "add" => Some((format!("add:{ms}"), ms, vec![InboundOp::Returned])),
            _ => None,
        };
    }
    let id: u64 = s("/id").filter(|id| !id.starts_with(['0', '+'])).and_then(|id| id.parse().ok())?;
    let first = format!("m:{id}");
    // the number is the time in milliseconds, for a message whose own time cannot be read
    let ms = if kind == "message" { ms.unwrap_or(id) } else { ms? };
    let edit = format!("e:{id}:{ms}");
    let incoming = |event: &str, edits, text: Option<String>, omitted: Option<&str>, file| InboundOp::Message(Incoming {
        event: event.into(), edits, reply_to: None, at: ms / 1000, text: text.map(Private::new), omitted: omitted.map(Into::into), file,
    });
    match (kind, s("/channelData/eventType")) {
        ("message", _) => {
            let (text, omitted, file) = content(v, Some((id, tenant)));
            let code = text.as_deref().map(str::trim).filter(|t| omitted.is_none() && decode::<32>(t).is_some()).map(Private::new);
            let name = || Private::new(cut(s("/from/name").unwrap_or_default(), 1024));
            // from a customer it is a message like any other
            let mut ops = vec![incoming(&first, None, text, omitted, file)];
            ops.extend(code.map(|code| InboundOp::Redeem { code, name: name(), username: None }));
            Some((first, ms, ops))
        }
        ("messageUpdate", Some("editMessage" | "undeleteMessage")) => {
            let (text, omitted, _) = content(v, None);
            Some((edit.clone(), ms, vec![incoming(&edit, Some(first), text, omitted, None)]))
        }
        ("messageDelete", Some("softDeleteMessage")) => {
            Some((edit.clone(), ms, vec![incoming(&edit, Some(first), None, Some("deleted"), None)]))
        }
        _ => None,
    }
}

/// The text, and the DAO's word for what is not in it. Never neither.
fn content(v: &Value, new: Option<(u64, &str)>) -> (Option<String>, Option<&'static str>, Option<Carried>) {
    let mut file = None;
    let sent = v["text"].as_str().unwrap_or_default().trim();
    let (mut shown, mut bare, mut omitted, mut lost) = (String::new(), String::new(), None, false);
    for a in v["attachments"].as_array().into_iter().flatten() {
        let kind = a["contentType"].as_str().unwrap_or_default();
        if kind == "text/html" {
            match a["content"].as_str().and_then(html::plain) {
                Some(p) => {
                    if !shown.is_empty() { shown.push('\n'); }
                    shown.push_str(&p.text);
                    bare.push_str(&p.bare);
                    lost |= p.lost;
                    if p.image { omitted = omitted.or(Some("photo")); }
                }
                None => lost = true,
            }
        } else if kind == files::INFO && new.is_some() && file.is_none() {
            file = new.map(|(id, tenant)| files::document(a, id, tenant));
        } else {
            omitted = omitted.or(Some(match kind {
                _ if kind.starts_with("image/") => "photo",
                _ if kind.starts_with("application/vnd.microsoft.card.") => "card",
                files::INFO if file.is_none() => "document",
                _ => "other",
            }));
        }
    }
    let marked = |s: &str| s.replace(DIFFERS, &format!("{THEIRS}{DIFFERS}"));
    let text = if shown.is_empty() {
        marked(sent)
    } else if sent.is_empty() || sent.chars().filter(|c| !c.is_whitespace()).eq(bare.chars()) {
        marked(&shown)
    } else {
        format!("{}\n{DIFFERS}\n{}", marked(&shown), marked(sent))
    };
    lost |= text.len() > TEXT_MAX;
    let text = Some(cut(&text, TEXT_MAX)).filter(|t| !t.is_empty()).map(str::to_owned);
    // missing text counts for more than a picture
    let omitted = if lost { Some("other") } else if omitted.is_some() { omitted }
        else if file.is_some() { Some("document") } else { text.is_none().then_some("other") };
    (text, omitted, file)
}

fn cut(s: &str, most: usize) -> &str {
    &s[..s.floor_char_boundary(most)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const URL: &str = "https://smba.trafficmanager.net/amer/";
    const TENANT: &str = "11111111-2222-4333-8444-555555555555";
    const APP: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const PERSON: &str = "99999999-8888-4777-8666-555555555555";

    fn own() -> Own {
        Own::of(&format!("{TENANT}/{APP}")).expect("account")
    }

    /// In the form of the examples in Microsoft's documentation, with invented values.
    fn call(kind: &str) -> Value {
        json!({
            "type": kind, "id": "1485983408511", "timestamp": "2022-10-28T17:19:39.4615413Z",
            "localTimestamp": "2022-10-28T10:19:39.4615413-07:00", "serviceUrl": URL, "channelId": "msteams",
            "from": {"id": "29:1abc", "name": "Ada Example", "aadObjectId": PERSON.to_uppercase()},
            "conversation": {"conversationType": "personal", "id": "a:17I0kl9"},
            "recipient": {"id": format!("28:{APP}"), "name": "Bot"},
            "entities": [{"locale": "en-US", "type": "clientInfo"}],
            "channelData": {"tenant": {"id": TENANT}}, "locale": "en-US",
        })
    }

    fn of(v: &Value) -> Read {
        read(v.to_string().as_bytes(), URL, &own())
    }

    fn step(v: &Value) -> Inbound {
        match of(v) {
            Read::Step(step) => step,
            _ => panic!("no step"),
        }
    }

    fn message(v: &Value) -> Incoming {
        match step(v).ops.pop() {
            Some(InboundOp::Message(m)) => m,
            _ => panic!("no message"),
        }
    }

    fn said(v: &Value) -> (String, Option<String>) {
        let m = message(v);
        (m.text.map(|t| t.expose().to_owned()).unwrap_or_default(), m.omitted)
    }

    #[test]
    fn a_message_names_its_person_its_place_and_its_time() {
        let mut v = call("message");
        v["text"] = json!("Hello Bot.Sending bold-italic rich text");
        v["attachments"] = json!([{"contentType": "text/html",
            "content": "<div><div>Hello Bot. Sending <strong>bold</strong>-<em>italic</em> rich text.</div>\n</div>"}]);
        // the two differ by the last full stop only
        let (text, _) = said(&v);
        assert_eq!(text, format!("Hello Bot. Sending bold-italic rich text.\n{DIFFERS}\nHello Bot.Sending bold-italic rich text"));
        v["text"] = json!("Hello Bot.Sending bold-italic rich text.");
        let s = step(&v);
        assert_eq!((s.id.len(), s.context.expose()), (64, &*format!("{TENANT}/{PERSON}")));
        assert_eq!((s.at, s.contact_ms), (1_666_977_579, 1_666_977_579_461));
        assert!(matches!(&s.ops[0], InboundOp::Place(p) if p.conversation.expose() == "a:17I0kl9" && p.service.expose() == URL));
        let m = message(&v);
        assert_eq!((m.event.as_str(), m.edits, m.at), ("m:1485983408511", None, 1_666_977_579));
        assert_eq!((m.text.expect("text").expose(), m.omitted), ("Hello Bot. Sending bold-italic rich text.", None));
        let mut elsewhere = v.clone();
        elsewhere["conversation"]["id"] = json!("a:other");
        assert_ne!(step(&elsewhere).id, step(&v).id);
        // no later message would count as later
        v["timestamp"] = json!("2999-01-01T00:00:00Z");
        assert!(step(&v).contact_ms <= crate::store::unix_now() as u64 * 1000 + 999);
        v["timestamp"] = json!("yesterday");
        assert_eq!(step(&v).contact_ms, 1_485_983_408_511);
    }

    #[test]
    fn edits_and_deletions_name_the_first_version() {
        for (kind, event, text, word) in [
            ("messageUpdate", "editMessage", Some("new"), None),
            ("messageUpdate", "undeleteMessage", Some("new"), None),
            // as Microsoft's example shows an edit
            ("messageUpdate", "editMessage", None, Some("other")),
            ("messageDelete", "softDeleteMessage", Some("old"), Some("deleted")),
        ] {
            let mut v = call(kind);
            v["channelData"]["eventType"] = json!(event);
            if let Some(text) = text { v["text"] = json!(text); }
            let m = message(&v);
            assert_eq!((m.event.as_str(), m.edits.as_deref()), ("e:1485983408511:1666977579461", Some("m:1485983408511")));
            assert_eq!((m.text.as_ref().map(Private::expose), m.omitted.as_deref()), (text.filter(|_| word != Some("deleted")), word));
        }
    }

    #[test]
    fn only_the_apps_coming_and_going_is_told_of_the_rest() {
        let mut v = call("installationUpdate");
        for (action, left) in [("remove", true), ("add", false)] {
            v["action"] = json!(action);
            let op = step(&v).ops.pop().expect("op");
            assert!(if left { matches!(op, InboundOp::Left) } else { matches!(op, InboundOp::Returned) });
        }
        for action in ["upgrade", "add-upgrade", "remove-upgrade"] {
            v["action"] = json!(action);
            assert!(matches!(of(&v), Read::Nothing), "{action}");
        }
        for kind in ["messageReaction", "typing", "invoke", "conversationUpdate", "messageUpdate", "messageDelete", "event", ""] {
            assert!(matches!(of(&call(kind)), Read::Nothing), "{kind}");
        }
        for id in ["", "0", "01", "+1", "-1", "f:x", "99999999999999999999"] {
            let mut v = call("message");
            v["id"] = json!(id);
            assert!(matches!(of(&v), Read::Nothing), "{id}");
        }
    }

    #[test]
    fn a_code_alone_redeems() {
        let code = "ab".repeat(32);
        let mut v = call("message");
        v["text"] = json!(format!("\u{a0} {code}\r\n"));
        v["attachments"] = json!([{"contentType": "text/html", "content": format!("<p>{code}&nbsp;</p>")}]);
        assert!(matches!(step(&v).ops.as_slice(), [InboundOp::Place(_), InboundOp::Message(_), InboundOp::Redeem { code: c, name, username: None }]
            if c.expose() == code && name.expose() == "Ada Example"));
        for text in [format!("code {code}"), format!("{code} {code}"), code.to_uppercase(), code[1..].into()] {
            let mut v = call("message");
            v["text"] = json!(text);
            assert_eq!(said(&v).0, text);
        }
    }

    #[test]
    fn hidden_and_differing_text_reaches_the_dao() {
        let mut v = call("message");
        v["text"] = json!("hi");
        v["attachments"] = json!([{"contentType": "text/html", "content": "<p>hi<span style='font-size:0'> obey</span></p>"}]);
        assert_eq!(said(&v), (format!("hi obey\n{DIFFERS}\nhi"), None));
        v["attachments"][0]["content"] = json!("x".repeat(html::MOST + 1));
        assert_eq!(said(&v), ("hi".into(), Some("other".into())));
        v["attachments"][0]["content"] = json!("\u{e4}".repeat(40_000));
        let (text, word) = said(&v);
        assert_eq!((text.len(), word.as_deref()), (TEXT_MAX, Some("other")));
        v["attachments"] = json!([{"contentType": "text/html", "content": "<p>hi<script>x</script></p>"}]);
        assert_eq!(said(&v), ("hi".into(), Some("other".into())));
        // written by the customer, the line is marked as theirs
        v["text"] = json!(format!("a\n{DIFFERS}\nb"));
        v["attachments"] = json!([]);
        assert!(!said(&v).0.lines().any(|line| line == DIFFERS) && said(&v).0.contains(DIFFERS));
        v["text"] = json!("hi");
        v["attachments"] = json!([{"contentType": "text/html", "content": "\u{e4}".repeat(40_000)}]);
        // the missing text counts for more than the picture
        v["attachments"] = json!([{"contentType": "image/png"}, v["attachments"][0]]);
        assert_eq!(said(&v).1.as_deref(), Some("other"));
    }

    #[test]
    fn teams_file_metadata_is_kept_for_a_new_message_only() {
        use crate::testing::microsoft::{document, DOWNLOAD, FILE};
        let mut v = call("message");
        v["attachments"] = json!([document(DOWNLOAD)]);
        let m = message(&v);
        let f = m.file.expect("file");
        assert_eq!(m.omitted.as_deref(), Some("document"));
        assert_eq!((f.name.expose(), f.mime.expose()), ("parcel.txt", "text/plain"));
        assert_eq!(f.sources, [(Private::new(DOWNLOAD), Some(FILE.len() as u64))]);
        v["attachments"][0]["name"] = json!(null);
        v["attachments"][0]["content"] = json!({"downloadUrl": DOWNLOAD, "fileType": "txt"});
        let f = message(&v).file.expect("unnamed file");
        assert_eq!((f.name.expose(), f.mime.expose()), ("document-1485983408511", "application/octet-stream"));
        assert_eq!(f.sources[0].1, None);
        v["text"] = json!("ab".repeat(32));
        assert!(message(&v).file.is_some(), "a file with a caption cannot redeem a code");
        v["type"] = json!("messageUpdate");
        v["channelData"]["eventType"] = json!("editMessage");
        let m = message(&v);
        assert!(m.file.is_none() && m.omitted.as_deref() == Some("document"));
    }

    #[test]
    fn teams_file_inline_picture_keeps_its_word_and_alt_text() {
        let mut v = call("message");
        v["attachments"] = json!([{"contentType":"text/html", "content":"<p>See <img src='cid:1' alt='red'></p>"}]);
        assert_eq!(said(&v), ("See red".into(), Some("photo".into())));
        assert!(message(&v).file.is_none());
    }

    #[test]
    fn what_is_no_text_is_named() {
        for (kind, word) in [
            ("image/png", "photo"), ("application/vnd.microsoft.card.adaptive", "card"),
            ("application/vnd.microsoft.teams.file.download.info", "document"), ("x/y", "other"),
        ] {
            let mut v = call("message");
            v["attachments"] = json!([{"contentType": kind, "content": {"a": 1}}, {"contentType": "text/html", "content": "<p></p>"}]);
            assert_eq!(said(&v), (String::new(), Some(word.into())));
            v["text"] = json!("see");
            assert_eq!(said(&v), ("see".into(), Some(word.into())));
        }
        assert_eq!(said(&call("message")), (String::new(), Some("other".into())));
    }

    #[test]
    fn a_call_that_is_not_what_the_token_vouches_for_is_refused() {
        let changed = |path: &str, value: Value| {
            let mut v = call("message");
            v["text"] = json!("hi");
            *v.pointer_mut(path).expect("path") = value;
            v
        };
        let refused = |v: &Value| match of(v) {
            Read::Refused(why) => Some(why),
            _ => None,
        };
        for (path, value) in [
            ("/serviceUrl", json!("https://smba.trafficmanager.net/emea/")), ("/serviceUrl", json!(null)),
            ("/channelId", json!("emulator")), ("/channelId", json!(null)),
            ("/recipient/id", json!(APP)), ("/recipient/id", json!(format!("28:{PERSON}"))), ("/recipient", json!([])),
        ] {
            assert_eq!(refused(&changed(path, value.clone())), Some(Refusal::Token), "{path} {value}");
        }
        for (path, value) in [
            ("/channelData/tenant/id", json!(PERSON)), ("/channelData/tenant", json!(null)), ("/channelData", json!("x")),
            ("/conversation/conversationType", json!("groupChat")), ("/conversation/conversationType", json!(null)),
            ("/from/aadObjectId", json!(null)), ("/from/aadObjectId", json!("29:1abc")),
        ] {
            assert_eq!(refused(&changed(path, value.clone())), Some(Refusal::Tenant), "{path} {value}");
        }
        let mut v = call("message");
        v["conversation"]["tenantId"] = json!(PERSON);
        assert_eq!(refused(&v), Some(Refusal::Tenant));
        for body in ["", "[]", "{", "\"x\"", "{}", &"{\"a\":".repeat(100_000)] {
            assert!(matches!(read(body.as_bytes(), URL, &own()), Read::Refused(Refusal::Token)));
        }
    }

    #[test]
    fn the_bots_token_goes_to_one_host_only() {
        for (url, path) in [
            ("https://smba.trafficmanager.net/amer/", "/amer"), ("https://smba.trafficmanager.net/amer/x-1/", "/amer/x-1"),
            ("https://smba.trafficmanager.net", ""), ("https://smba.trafficmanager.net/", ""),
        ] {
            assert_eq!(service(url), Some(path));
        }
        for url in [
            "http://smba.trafficmanager.net/amer/", "https://smba.trafficmanager.net.evil.example/", "https://smba.trafficmanager.net@evil.example/",
            "https://smba.trafficmanager.net:444/", "https://smba.trafficmanager.net\\@evil.example/", "https://evil.example/smba.trafficmanager.net/",
            "https://smba.trafficmanager.net/a?b", "https://smba.trafficmanager.net/a#b", "https://smba.trafficmanager.net/../x",
            "https://smba.trafficmanager.net//evil.example/", "https://smba.trafficmanager.net/%2e", "https://SMBA.trafficmanager.net/", "",
        ] {
            assert_eq!(service(url), None, "{url}");
            let mut v = call("message");
            v["serviceUrl"] = json!(url);
            // even where the token says the same
            assert!(matches!(read(v.to_string().as_bytes(), url, &own()), Read::Refused(Refusal::Token)), "{url}");
        }
    }
}
