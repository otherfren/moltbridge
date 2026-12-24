//! Calls as raw as a contract test needs them: any method, header and body.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub struct Call<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// `Host` is added unless given.
pub async fn http(port: u16, call: Call<'_>) -> Result<Reply, String> {
    let mut head = format!("{} {} HTTP/1.1\r\nConnection: close\r\n", call.method, call.path);
    if !call.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("host")) {
        head += &format!("Host: 127.0.0.1:{port}\r\n");
    }
    for (name, value) in call.headers {
        head += &format!("{name}: {value}\r\n");
    }
    if call.method == "POST" {
        head += &format!("Content-Length: {}\r\n", call.body.len());
    }
    head += "\r\n";
    let whole = async {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await?;
        s.write_all(head.as_bytes()).await?;
        // refused before it is read to its end
        let _ = s.write_all(&call.body).await;
        let mut said = Vec::new();
        match s.read_to_end(&mut said).await {
            Err(e) if said.is_empty() => Err(e),
            _ => Ok(said),
        }
    };
    let said = tokio::time::timeout(Duration::from_secs(60), whole).await;
    let said = said.map_err(|_| "no reply in time".to_owned())?.map_err(|e| e.to_string())?;
    parse(&said).ok_or_else(|| "no reply".to_owned())
}

pub fn parse(said: &[u8]) -> Option<Reply> {
    let at = said.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&said[..at]).ok()?;
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n.to_ascii_lowercase(), v.trim().to_owned())).collect();
    let mut r = Reply { status, headers, body: said[at + 4..].to_vec() };
    if r.header("transfer-encoding").is_some() {
        r.body = unchunk(&r.body)?;
    }
    Some(r)
}

fn unchunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let at = b.windows(2).position(|w| w == b"\r\n")?;
        let n = usize::from_str_radix(std::str::from_utf8(&b[..at]).ok()?.trim(), 16).ok()?;
        b = &b[at + 2..];
        if n == 0 {
            return Some(out);
        }
        out.extend(b.get(..n)?);
        b = b.get(n + 2..)?;
    }
}
