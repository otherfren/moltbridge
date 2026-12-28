//! Replies as an operator reads them.

use std::fmt::Write as _;

use serde_json::Value;

use super::commands::Request;
use super::storage::MB;
use crate::store::{unix_now, Lineage};

/// Characters that steer a terminal or turn the reading direction.
fn steers(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Customers choose their names.
fn plain(v: &Value) -> String {
    harmless(v.as_str().unwrap_or_default())
}

pub(super) fn harmless(text: &str) -> String {
    text.chars().map(|c| if steers(c) { '?' } else { c }).collect()
}

/// The same reply in one line, with such characters escaped. They only stand inside strings.
pub(super) fn json(reply: &Value) -> String {
    let mut out = String::new();
    for c in reply.to_string().chars() {
        let _ = if steers(c) { write!(out, "\\u{:04x}", c as u32) } else { write!(out, "{c}") };
    }
    out
}

fn age(secs: i64) -> String {
    match secs.max(0) {
        s @ 0..120 => format!("{s} s"),
        s @ 120..7200 => format!("{} min", s / 60),
        s @ 7200..172_800 => format!("{} h", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

/// A size, rounded down, so that a file of the size shown fits.
fn size(n: u64) -> String {
    match n {
        0..1024 => format!("{n} bytes"),
        1024..1_000_000 => format!("{} KB", n / 1024),
        _ if n % 1_000_000 < 100_000 => format!("{} MB", n / 1_000_000),
        _ => format!("{}.{} MB", n / 1_000_000, n % 1_000_000 / 100_000),
    }
}

/// What may leave where a reply goes as one message, one line.
pub(super) fn files_together() -> String {
    format!("to customers up to {}, text and files together", size(crate::bridge::FILE_OUT_MAX))
}

/// The sizes of files, one line. `from`: what the DAO takes of a customer, `None` before it was asked.
pub(super) fn files(from: Option<u64>) -> String {
    format!("{}, to customers up to {}", incoming(from), size(crate::bridge::FILE_OUT_MAX))
}

fn incoming(from: Option<u64>) -> String {
    use crate::bridge::FILE_IN_MAX;
    match from {
        None => "from customers not asked yet".into(),
        Some(0) => "none from customers - the DAO takes none".into(),
        Some(n) if n < FILE_IN_MAX => format!("from customers up to {} - the DAO can raise it by vote", size(n)),
        Some(n) => format!("from customers up to {}", size(n)),
    }
}

pub(super) fn teams_files(config: &super::config::Config, from: Option<u64>) -> String {
    if config.tor.is_some() { return "no downloads over Tor, text replies".into(); }
    let method = if config.teams.as_ref().is_some_and(|t| t.secret_ends.is_none()) {
        "certificate"
    } else {
        "tempauth only - certificate missing"
    };
    format!("{} ({method}), text replies", incoming(from))
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

pub(super) fn text(request: &Request, reply: &Value) -> String {
    match request {
        Request::Identity {} => plain(&reply["machine_key"]),
        Request::Export { undo: false } => format!("customers {} - digest {}", reply["customers"], plain(&reply["digest"])),
        Request::Status {} => status(reply),
        Request::Customers {} => customers(reply),
        Request::Invites {} => invites(reply),
        Request::Invite { .. } => plain(&reply["link"]),
        _ => plain(&reply["done"]),
    }
}

pub(super) fn setup(reply: &Value) -> String {
    format!(
        "{}\nThis node: {}.\nIt speaks for no other: look at every node whose agents read requests.",
        plain(&reply["done"]), plain(&reply["node"]["text"]),
    )
}

fn counts(v: &Value, names: &[&str]) -> String {
    names.iter().map(|n| format!("{} {n}", v[*n])).collect::<Vec<_>>().join(", ")
}

pub(super) fn backup(
    (stored, mut report): (Lineage, Value),
    marked: Option<Lineage>,
    install: bool,
    as_json: bool,
) -> String {
    let state = match marked {
        None => "no_marker",
        Some(m) if m.id != stored.id => "other",
        Some(m) if m.commits > stored.commits => {
            report["commits"] = (m.commits - stored.commits).into();
            "older"
        }
        Some(_) => {
            report["may_repeat"] = serde_json::json!({"messages": 0, "answers": 0});
            "current"
        }
    };
    report["state"] = state.into();
    if install {
        let next = if state == "current" {
            "molt-bridge run"
        } else {
            "molt-bridge run --accept-restored-state"
        };
        report["next"] = next.into();
    }
    if as_json {
        return json(&report);
    }
    let s = &report;
    let state = match state {
        "older" => format!("older by {} commits", s["commits"]),
        "other" => "other lineage".into(),
        "no_marker" => "no marker".into(),
        _ => "current".into(),
    };
    let mut text = format!(
        "made {} ago - {state}\ncustomers {}\nmessages {}\nanswers {}\nmay repeat {}",
        age(unix_now() - s["made_at"].as_i64().unwrap_or_default()), s["customers"],
        counts(&s["messages"], &["new", "submitting", "undecided", "open", "closed"]),
        counts(&s["answers"], &["waiting", "uncertain", "failed", "unconfirmed"]),
        counts(&s["may_repeat"], &["messages", "answers"]),
    );
    if s["index"] == "mismatch" {
        text.push_str("\nThe index does not match the messages. Restoring this backup repairs it.");
    }
    if let Some(next) = s["next"].as_str() {
        let _ = write!(text, "\nNext: {next}");
    }
    text
}

fn storage(s: &Value) -> String {
    let disk = &s["storage"];
    let mb = |name: &str| disk[name].as_u64().map_or_else(|| "?".into(), |n| (n / MB).to_string());
    let mut text = plain(&disk["state"]);
    if let Some(reason) = disk["reason"].as_str() {
        let _ = write!(text, " ({reason})");
    }
    let _ = write!(text, " - {} of {} MB used, {} MB free", mb("used"), mb("budget"), mb("disk_free"));
    if disk["state"] == "paused" && s["provider"].as_str().is_none_or(|p| p == "telegram") {
        text.push_str(" - Telegram keeps updates for 24 hours");
    }
    text
}

fn bridge_status(s: &Value) -> String {
    let mut rows: Vec<(&str, String)> = Vec::new();
    rows.push(("up", age(s["up"].as_i64().unwrap_or_default())));
    rows.push(("mode", "bridge".into()));
    rows.push(("bot", format!("{} - {}", plain(&s["bot"]), plain(&s["state"]))));
    if let Some(why) = s["machine"].as_str() {
        rows.push(("machine", format!("{why} - nothing new is read or told here")));
    }
    for messenger in ["telegram", "microsoft"] {
        if let Some(error) = s[messenger]["error"].as_str() {
            rows.push((messenger, format!("failing for {} - {error}", age(s[messenger]["failing"].as_i64().unwrap_or_default()))));
        }
    }
    if let Some(how) = s["one_way"].as_str() { rows.push(("mail", how.into())); }
    if let Some(why) = s["trial"].as_str() { rows.push(("trial", why.into())); }
    let refused = &s["refused_calls"];
    if ["token", "tenant", "guest"].iter().any(|why| refused[why].as_u64().is_some_and(|n| n > 0)) {
        rows.push(("refused", format!("calls: token {}, tenant {}, guest {}", refused["token"], refused["tenant"], refused["guest"])));
    }
    if let Some(why) = s["sending"]["waits"].as_str() {
        rows.push(("sending", format!("nothing leaves - {why}")));
    }
    if let Some(error) = s["sending"]["trouble"]["error"].as_str() {
        let failing = age(s["sending"]["trouble"]["failing"].as_i64().unwrap_or_default());
        rows.push(("sending", format!("failing for {failing} - {error}")));
    }
    if let Some(secs) = s["sending"]["last_answer"].as_i64() {
        rows.push(("sending", format!("waiting for the mail server's last answer for {}", age(secs))));
    }
    rows.push(("dao", s["dao"].as_str().map_or_else(|| "ok".into(), str::to_owned)));
    rows.push(("to tell", counts(&s["waiting"], &["redemptions", "contacts", "customers", "reports"])));
    rows.push(("files", plain(&s["files"])));
    if s["storage"].is_object() { rows.push(("storage", storage(s))); }
    rows.push(("dropped", s["dropped"].to_string()));
    let starts = (s["starts"]["waiting"].as_u64().unwrap_or(0), s["starts"]["dropped"].as_u64().unwrap_or(0));
    if starts != (0, 0) {
        rows.push(("starts", format!("{} waiting for the invitations, {} dropped unjudged", starts.0, starts.1)));
    }
    let blocked = (s["blocked"]["waiting"].as_u64().unwrap_or(0), s["blocked"]["dropped"].as_u64().unwrap_or(0));
    if blocked != (0, 0) {
        rows.push(("blocked", format!("{} messages waiting for the customers, {} dropped", blocked.0, blocked.1)));
    }
    rows.push(("conflicts", s["conflicts"].to_string()));
    for r in list(&s["seats"]) {
        rows.push(("waiting", format!("{} for seats, {} of {}", plain(&r["reply"]), r["have"], r["need"])));
    }
    for r in list(&s["later"]) {
        let tries = r["tries"].as_u64().filter(|n| *n > 0).map(|n| format!(", {n} of 5 tries broke off")).unwrap_or_default();
        let next = age(r["seconds"].as_i64().unwrap_or_default());
        rows.push(("waiting", format!("{} not taken yet{tries} - next try in {next}", plain(&r["reply"]))));
    }
    for r in list(&s["held"]) {
        let why = match (r["why"].as_str(), r["seconds"].as_i64()) {
            (Some("held"), Some(s)) => format!("customer held, {} left", age(s)),
            _ => "bot paused".into(),
        };
        rows.push(("waiting", format!("{} {why} - customer {}", plain(&r["reply"]), plain(&r["customer"]))));
    }
    for r in list(&s["resting"]) {
        let left = age(r["seconds"].as_i64().unwrap_or_default());
        rows.push(("customer", format!("{} over the DAO's limit, messages wait {left}", plain(&r["customer"]))));
    }
    for r in list(&s["uncertain"]) {
        let id = r["message_id"].as_str().map(|id| format!(" - Message-ID {id}")).unwrap_or_default();
        rows.push(("uncertain", format!("{} part {}{id}", plain(&r["reply"]), r["part"])));
    }
    for r in list(&s["stopped"]) {
        let of = if r["customer"].is_string() { format!(" - customer {}", plain(&r["customer"])) } else { String::new() };
        rows.push(("stopped", format!("{} {}{of}", plain(&r["reply"]), plain(&r["why"]).replace('_', " "))));
    }
    if let Some(id) = s["old_key"].as_str() {
        rows.push(("old key", format!("{id} - have it revoked in the DAO")));
        if s["api_mode"] == "kept" {
            rows.push(("api mode", "tables kept - work left in them".into()));
        }
        if s["api_mode"] != "there" {
            rows.push(("backups", "none from before the switch may be started".into()));
        }
    }
    rows.iter().map(|(name, value)| format!("{name:<10} {value}")).collect::<Vec<_>>().join("\n")
}

fn status(s: &Value) -> String {
    if s["mode"] == "bridge" { return bridge_status(s); }
    let mut rows: Vec<(&str, String)> = Vec::new();
    let contact = |side: &str| match (s[side]["last_contact"].as_i64(), s["now"].as_i64()) {
        (Some(at), Some(now)) => format!("last contact {} ago", age(now - at)),
        _ => "no contact yet".into(),
    };
    let r = &s["requests"];
    rows.push(("up", age(s["up"].as_i64().unwrap_or_default())));
    if let Some(at) = s["exported_at"].as_i64() {
        let since = age(s["now"].as_i64().unwrap_or_default().saturating_sub(at));
        rows.push(("admission", format!("stopped {since} ago - use export --undo to resume")));
    }
    rows.push(("telegram", contact("telegram")));
    rows.push(("door", contact("door")));
    if s["node"].is_object() {
        rows.push(("this node", plain(&s["node"]["text"])));
    }
    if list(&s["warnings"]).any(|w| w == "unproven") {
        rows.push(("warning", "existing customers continue - new invitations refused".into()));
    }
    rows.push(("messages", counts(&s["messages"], &["new", "submitting", "undecided", "open", "closed"])));
    if let Some(seconds) = s["messages"]["oldest_waiting_s"].as_i64() {
        rows.push(("oldest", age(seconds)));
    }
    rows.push(("storage", storage(s)));
    rows.push(("requests", format!(
        "{} of {} open, {} of {} in the last hour", r["open"], r["open_limit"], r["last_hour"], r["hour_limit"],
    )));
    rows.push(("answers", counts(&s["answers"], &["waiting", "sending", "uncertain", "failed", "unconfirmed"])));
    rows.push(("dropped", s["dropped"].to_string()));
    for (why, n) in s["held"].as_object().into_iter().flatten() {
        rows.push(("held", format!("{n} {}", why.replace('_', " "))));
    }
    if let Some(n) = s["blocked_on_the_way"].as_u64().filter(|n| *n > 0) {
        rows.push(("not held", format!("{n} of a blocked customer, already on its way to the DAO")));
    }
    for w in list(&s["waits"]) {
        rows.push(("wait", format!("{}: {}, next try in {} s", plain(&w["what"]), plain(&w["reason"]), w["seconds"])));
    }
    for u in list(&s["uncertain"]) {
        rows.push(("uncertain", format!("{} part {} of {}", plain(&u["answer"]), u["part"], u["parts"])));
    }
    rows.extend(list(&s["undecided"]).map(|u| ("undecided", format!("{} {}", plain(&u["message"]), plain(&u["keys"])))));
    rows.extend(list(&s["untold"]).map(|id| ("untold", format!("{} failed, and the DAO does not know", plain(id)))));
    rows.extend(list(&s["failed"]).map(|id| ("failed", plain(id))));
    if let Some(n) = s["shelf"]["waiting"].as_u64().filter(|n| *n > 0) {
        let full = if s["shelf"]["full"] == true { ". Full: others wait at the DAO, unread" } else { "" };
        rows.push(("shelf", format!("{n} from the DAO to an unknown request{full}")));
    }
    rows.extend(list(&s["unclaimed"]).map(|n| ("unclaimed", format!("{} {}", plain(&n["id"]), plain(&n["why"]).replace('_', " ")))));
    rows.iter().map(|(name, value)| format!("{name:<10} {value}")).collect::<Vec<_>>().join("\n")
}

fn invites(reply: &Value) -> String {
    let now = reply["now"].as_i64().unwrap_or_default();
    let mut lines = Vec::new();
    for i in list(&reply["invites"]) {
        let left = i["expires_at"].as_i64().unwrap_or_default() - now;
        lines.push(format!("{}  {} left", plain(&i["id"]), age(left)));
    }
    if lines.is_empty() { "No open invitations.".into() } else { lines.join("\n") }
}

fn customers(reply: &Value) -> String {
    let mut lines = Vec::new();
    for c in list(&reply["customers"]) {
        let mut name = plain(&c["first_name"]);
        if c["last_name"].is_string() {
            name = format!("{name} {}", plain(&c["last_name"]));
        }
        if c["username"].is_string() {
            name = format!("{name} @{}", plain(&c["username"]));
        }
        let state = plain(&c["state"]);
        lines.push(format!("{:<12} {state:<8} {name}: {}", c["id"].to_string(), counts(c, &["waiting", "open", "dropped"])));
        for what in ["uncertain", "undecided"] {
            lines.extend(list(&c[what]).map(|id| format!("{:<12} {what} {}", "", plain(id))));
        }
    }
    if lines.is_empty() { "No customers yet.".into() } else { lines.join("\n") }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn backup_only_warns_on_an_index_mismatch() {
        let show = |index| {
            let report = (Lineage::new().expect("lineage"), json!({"made_at": unix_now(), "index": index}));
            backup(report, None, false, false)
        };
        assert!(!show("ok").contains("index"));
        assert!(!show("rebuild").contains("index"));
        assert!(show("mismatch").ends_with("The index does not match the messages. Restoring this backup repairs it."));
    }

    #[test]
    fn the_bridge_says_what_keeps_it_from_its_work() {
        let quiet = json!({"mode": "bridge", "up": 5, "bot": "00000000000000aa", "state": "on", "waiting": {}});
        let text = bridge_status(&quiet);
        for row in ["machine", "telegram", "waiting", "customer "] {
            assert!(!text.lines().any(|l| l.starts_with(row)), "{text}");
        }
        let mut s = quiet;
        s["machine"] = json!("another machine is named");
        s["telegram"] = json!({"failing": 720, "error": "telegram: token refused"});
        s["held"] = json!([
            {"reply": "r1", "customer": "c1", "why": "held", "seconds": 840},
            {"reply": "r2", "customer": "c2", "why": "paused", "seconds": null},
        ]);
        s["resting"] = json!([{"customer": "c3", "seconds": 40}]);
        s["storage"] = json!({"state": "paused", "reason": "disk", "used": MB, "budget": 100 * MB, "disk_free": 63 * MB});
        let text = bridge_status(&s);
        for line in [
            "machine    another machine is named - nothing new is read or told here",
            "telegram   failing for 12 min - telegram: token refused",
            "storage    paused (disk) - 1 of 100 MB used, 63 MB free - Telegram keeps updates for 24 hours",
            "waiting    r1 customer held, 14 min left - customer c1",
            "waiting    r2 bot paused - customer c2",
            "customer   c3 over the DAO's limit, messages wait 40 s",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}\n{text}");
        }
    }

    #[test]
    fn an_email_bot_is_shown_with_what_its_operator_needs() {
        let text = bridge_status(&json!({
            "mode": "bridge", "provider": "email", "up": 5, "bot": "00000000000000aa", "state": "on", "waiting": {},
            "storage": {"state": "paused", "reason": "disk", "used": MB, "budget": 100 * MB, "disk_free": 63 * MB},
            "sending": {"waits": null, "last_answer": null, "trouble": {"failing": 720, "error": "connect: deadline passed"}},
            "uncertain": [{"reply": "r1", "part": 1, "message_id": "<00aa@example.org>"}],
            "later": [{"reply": "r2", "seconds": 720, "tries": 0}, {"reply": "r3", "seconds": 720, "tries": 2}],
        }));
        for line in [
            "storage    paused (disk) - 1 of 100 MB used, 63 MB free",
            "sending    failing for 12 min - connect: deadline passed",
            "uncertain  r1 part 1 - Message-ID <00aa@example.org>",
            "waiting    r2 not taken yet - next try in 12 min",
            "waiting    r3 not taken yet, 2 of 5 tries broke off - next try in 12 min",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}\n{text}");
        }
    }

    #[test]
    fn status_names_the_wait_for_the_last_answer() {
        let mut s = json!({"mode": "bridge", "up": 5, "bot": "00000000000000aa", "state": "on", "waiting": {}});
        assert!(!bridge_status(&s).contains("sending"));
        s["sending"] = json!({"waits": null, "last_answer": 240});
        assert!(bridge_status(&s).lines().any(|l| l == "sending    waiting for the mail server's last answer for 4 min"));
        s["sending"] = json!({"waits": "login refused", "last_answer": null});
        assert!(bridge_status(&s).lines().any(|l| l == "sending    nothing leaves - login refused"));
    }

    #[test]
    fn status_and_doctor_name_the_size_limit() {
        assert_eq!(files_together(), "to customers up to 20 MB, text and files together");
    }

    #[test]
    fn a_size_is_never_shown_larger_than_it_is() {
        let from = |n| files(Some(n));
        assert!(from(65_536).starts_with("from customers up to 64 KB - the DAO"));
        assert!(from(100).starts_with("from customers up to 100 bytes - "));
        assert!(from(1_999_999).starts_with("from customers up to 1.9 MB - "));
        assert!(from(4_000_000).starts_with("from customers up to 4 MB - "));
        assert!(from(5_000_000).ends_with("from customers up to 5 MB, to customers up to 20 MB"));
    }

    #[test]
    fn backup_shows_the_age() {
        let made = unix_now() - 3 * 3600;
        let report = (Lineage::new().expect("lineage"), json!({"made_at": made}));
        assert!(backup(report, None, false, false).starts_with("made 3 h ago"));
    }

    #[test]
    fn invitation_code_in_place_of_an_id_is_hidden_in_debug() {
        let code = "0123456789abcdef0123456789abcdef";
        let request: Request = serde_json::from_value(json!({"command": "revoke_invite", "id": code})).expect("request");
        assert!(!format!("{request:?}").contains(code));
    }

    #[test]
    fn a_full_shelf_is_said() {
        let row = |full| status(&json!({"shelf": {"waiting": 100, "full": full}}));
        assert!(row(true).ends_with("100 from the DAO to an unknown request. Full: others wait at the DAO, unread"));
        assert!(row(false).ends_with("100 from the DAO to an unknown request"));
    }

    #[test]
    fn a_name_cannot_steer_the_terminal() {
        let evil = "A\u{1b}[2J\nroot \u{9b}2J\u{202e}x";
        let reply = json!({"customers": [{
            "id": 5, "state": "active", "first_name": evil, "username": null, "last_name": null,
            "waiting": 1, "open": 0, "dropped": 0, "uncertain": ["ab"], "undecided": [],
        }]});
        let shown = text(&Request::Customers {}, &reply);
        assert_eq!(shown, "5            active   A?[2J?root ?2J?x: 1 waiting, 0 open, 0 dropped\n             uncertain ab");
        let line = json(&reply);
        assert!(!line.chars().any(steers));
        assert_eq!(serde_json::from_str::<Value>(&line).expect("json"), reply);
    }
}
