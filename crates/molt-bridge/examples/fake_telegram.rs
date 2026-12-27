//! The simulated Telegram as a program, for runs against real nodes. Local only; it speaks to nobody.
//!
//! `cargo run --features testing --example fake_telegram -- [--port N] [--token T] [--bot ID]`
//!
//! Prints `{"ready":true,"url":..}`, then reads one JSON object a line and answers each with one line,
//! `{"ok":true,..}` or `{"error":..}`. Every message the bot sent is printed as `{"sent":{..}}`.
//!
//! `do`: `message` (chat, text, name?), `file` (chat, id, kind?, name?, mime?, caption?, path | size),
//! `edit` (chat, message, text? and the fields of `file`), `block`, `unblock` (chat), `token` (token, bot?),
//! `hold`, `go on` (chat: sends to it wait), `cut` (method: the next call is taken and the connection
//! dropped before the answer), `fail` (method, code, description), `retry` (method, seconds),
//! `gone` (id: the file is no longer there), `calls`.

use std::io::{BufRead, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use molt_bridge::testing::telegram::{Break, FakeTelegram, Fault, Person, Sent, BOT_ID, TOKEN};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn say(line: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sent(s: &Sent) -> Value {
    let file = s.file.as_ref().map(|(name, mime, bytes)| {
        json!({"name": name, "mime": mime, "size": bytes.len(), "sha256": hex(&Sha256::digest(bytes))})
    });
    let method = if file.is_some() { "sendDocument" } else { "sendMessage" };
    json!({"sent": {
        "method": method, "chat": s.chat_id, "message": s.message_id, "text": s.text, "file": file,
        "reply_to": s.params.get("reply_parameters").or_else(|| s.params.get("reply_to_message_id")),
    }})
}

/// The content fields of a message with a file; the bytes are held for the download.
fn content(t: &FakeTelegram, v: &Value) -> Result<Value, String> {
    let text = |key: &str| v[key].as_str();
    let mut content = json!({});
    if let Some(id) = text("id") {
        let bytes = match (text("path"), v["size"].as_u64()) {
            (Some(path), _) => std::fs::read(path).map_err(|e| format!("{path}: {e}"))?,
            (None, Some(size)) => vec![7; usize::try_from(size).map_err(|_| "size")?],
            (None, None) => return Err("path or size".into()),
        };
        let mut file = json!({"file_id": id, "file_size": bytes.len()});
        for (key, field) in [("name", "file_name"), ("mime", "mime_type")] {
            if let Some(value) = text(key) { file[field] = json!(value); }
        }
        t.hold_file(id, Some(&bytes));
        let kind = text("kind").unwrap_or("document");
        content[kind] = if kind == "photo" { json!([file]) } else { file };
        if let Some(caption) = text("caption") { content["caption"] = json!(caption); }
    } else if let Some(body) = text("text") {
        content["text"] = json!(body);
    } else {
        return Err("text or id".into());
    }
    Ok(content)
}

fn act(t: &FakeTelegram, v: &Value) -> Result<Value, String> {
    let text = |key: &str| v[key].as_str().ok_or(format!("{key} is missing"));
    let number = |key: &str| v[key].as_i64().ok_or(format!("{key} is missing"));
    let person = || Ok::<_, String>(Person::new(number("chat")?, v["name"].as_str().unwrap_or("Customer")));
    Ok(match text("do")? {
        "message" => json!({"ok": true, "message": t.message(&person()?, text("text")?)}),
        "file" => {
            text("id")?;
            json!({"ok": true, "message": t.post(&person()?, content(t, v)?)})
        }
        "edit" => {
            t.edit(&person()?, number("message")?, content(t, v)?);
            json!({"ok": true})
        }
        "block" => {
            t.block(&person()?);
            json!({"ok": true})
        }
        "unblock" => {
            t.unblock(&person()?);
            json!({"ok": true})
        }
        "token" => {
            t.set_token(text("token")?, v["bot"].as_i64().unwrap_or(BOT_ID));
            json!({"ok": true})
        }
        on @ ("hold" | "go on") => {
            t.stall(number("chat")?, on == "hold");
            json!({"ok": true})
        }
        "cut" => {
            t.fault(text("method")?, Fault::After(Break::Cut));
            json!({"ok": true})
        }
        "fail" => {
            let code = u16::try_from(number("code")?).map_err(|_| "code")?;
            t.fault(text("method")?, Fault::error(code, text("description")?));
            json!({"ok": true})
        }
        "retry" => {
            t.fault(text("method")?, Fault::retry_after(v["seconds"].as_u64().ok_or("seconds is missing")?));
            json!({"ok": true})
        }
        "gone" => {
            t.drop_file(text("id")?);
            json!({"ok": true})
        }
        "calls" => json!({"ok": true, "send_calls": t.send_calls(), "sent": t.sent().len(), "downloads": t.downloads().len()}),
        other => return Err(format!("unknown: {other}")),
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let port = arg("--port").map_or(0, |p| p.parse().expect("--port"));
    let t = FakeTelegram::start_at(port).await;
    let bot = arg("--bot").map_or(BOT_ID, |b| b.parse().expect("--bot"));
    t.set_token(&arg("--token").unwrap_or_else(|| TOKEN.into()), bot);
    // messages carry the time of the day they are sent on
    let real = || SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let on_time = |t: &FakeTelegram| t.advance(Duration::from_secs(u64::try_from(real() - t.now()).unwrap_or(0)));
    say(&json!({"ready": true, "url": t.origin(), "bot": bot}));

    let (lines, mut read) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if lines.send(line).is_err() { break; }
        }
    });
    let mut told = 0;
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    loop {
        tokio::select! {
            line = read.recv() => {
                let Some(line) = line else { break };
                if line.trim().is_empty() { continue; }
                on_time(&t);
                let done = serde_json::from_str::<Value>(&line).map_err(|e| e.to_string()).and_then(|v| act(&t, &v));
                say(&done.unwrap_or_else(|error| json!({"error": error})));
            }
            _ = tick.tick() => {
                let all = t.sent();
                for s in &all[told.min(all.len())..] {
                    say(&sent(s));
                }
                told = all.len();
            }
        }
    }
}
