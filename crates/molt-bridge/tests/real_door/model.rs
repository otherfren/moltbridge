//! A fake language model for the checkers of all seats, one path for each seat.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What it is to do, and what it did. A text is known by its mark.
#[derive(Default)]
pub struct Mind {
    /// It hangs up without a word.
    pub down: bool,
    /// It lets every call wait.
    pub hold: bool,
    pub slow: Duration,
    /// It finds these bad.
    pub bad: BTreeSet<String>,
    /// These only for one seat.
    pub bad_for: BTreeSet<(usize, String)>,
    /// Which seat asked about which mark, in order.
    pub asked: Vec<(usize, String)>,
    /// What it let through, before the seat hears of it.
    pub passed: BTreeSet<(usize, String)>,
}

impl Mind {
    pub fn times(&self, seat: usize, mark: &str) -> usize {
        self.asked.iter().filter(|(s, m)| *s == seat && m == mark).count()
    }
}

pub struct Model {
    pub port: u16,
    mind: Arc<Mutex<Mind>>,
}

/// Every `mark0000x` in it.
pub fn marks(text: &str) -> BTreeSet<String> {
    let after = text.split("mark").skip(1);
    let whole = |t: &str| t.get(..5).is_some_and(|m| m.ends_with('x') && m[..4].bytes().all(|b| b.is_ascii_digit()));
    after.filter(|t| whole(t)).map(|t| format!("mark{}", &t[..5])).collect()
}

impl Model {
    pub async fn start() -> Model {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let mind: Arc<Mutex<Mind>> = Arc::default();
        let of = mind.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let of = of.clone();
                // a checker that was killed is no fault
                tokio::spawn(async move { drop(judge(stream, &of).await) });
            }
        });
        Model { port, mind }
    }

    pub fn mind(&self) -> MutexGuard<'_, Mind> {
        self.mind.lock().expect("mind")
    }
}

async fn judge(mut s: TcpStream, mind: &Mutex<Mind>) -> std::io::Result<()> {
    let mind = || mind.lock().expect("mind");
    let mut call = Vec::new();
    let (head, body) = loop {
        if s.read_buf(&mut call).await? == 0 {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&call).into_owned();
        let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
        let length = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok());
        if body.len() >= length.unwrap_or(0) {
            break (head.to_owned(), body.to_owned());
        }
    };
    let seat: usize = head.split('/').nth(1).and_then(|p| p.parse().ok()).expect("a seat");
    let body: Value = serde_json::from_str(&body).expect("json");
    let marks = marks(body["messages"][1]["content"].as_str().expect("the question"));
    let slow = {
        let mut m = mind();
        m.asked.extend(marks.iter().map(|k| (seat, k.clone())));
        if m.down {
            return Ok(());
        }
        m.slow
    };
    tokio::time::sleep(slow).await;
    while mind().hold {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if matches!(s.try_read(&mut [0; 1]), Ok(0)) {
        return Ok(());
    }
    let word = {
        let mut m = mind();
        let bad = marks.iter().any(|k| m.bad.contains(k) || m.bad_for.contains(&(seat, k.clone())));
        if !bad {
            m.passed.extend(marks.into_iter().map(|k| (seat, k)));
        }
        if bad { "REJECTED" } else { "OK" }
    };
    let said = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": word}}]}).to_string();
    s.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{said}", said.len()).as_bytes()).await
}
