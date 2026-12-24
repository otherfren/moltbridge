//! One hand for both doors: what the DAO decides, and what a client then reads.

use std::time::Duration;

use molt_bridge::testing::door::{self as fake, key, FakeDoor, Mode};
use serde_json::{json, Value};

use super::lab::{until, Lab};
use super::wire::{http, Call, Reply};

pub enum Dao {
    Fake(FakeDoor),
    Real { lab: Box<Lab>, id: String },
}

pub struct Door {
    pub dao: Dao,
    /// Good now.
    pub key: String,
    renewals: u8,
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub open: usize,
    pub bytes: usize,
    pub per_minute: usize,
    pub polls: usize,
}

/// Enough for everything here.
pub const WIDE: Limits = Limits { open: 100, bytes: 65_536, per_minute: 1000, polls: 6000 };

impl Limits {
    fn json(self) -> Value {
        json!({"open": self.open, "bytes": self.bytes, "per_min": self.per_minute, "per_hour": 1000, "polls_per_min": self.polls})
    }
}

impl Door {
    pub async fn fake() -> Door {
        let door = Door { dao: Dao::Fake(FakeDoor::start().await), key: key(0), renewals: 0 };
        door.limit(WIDE).await;
        door
    }

    pub async fn real(lab: Lab) -> Door {
        let (id, key) = lab.key(WIDE.json()).await;
        let took = lab.ready(0, &key, 180).await;
        eprintln!("door serves {} s after the key", took.as_secs());
        Door { dao: Dao::Real { lab: Box::new(lab), id }, key, renewals: 0 }
    }

    pub fn port(&self) -> u16 {
        match &self.dao {
            Dao::Fake(d) => d.origin().rsplit(':').next().and_then(|p| p.parse().ok()).expect("port"),
            Dao::Real { lab, .. } => lab.seats[0].door,
        }
    }

    pub async fn call(&self, method: &str, path: &str, body: &str) -> Reply {
        let auth = format!("Bearer {}", self.key);
        let mut headers = vec![("Authorization", auth.as_str())];
        if !body.is_empty() {
            headers.push(("Content-Type", "application/json"));
        }
        self.raw(Call { method, path, headers: &headers, body: body.as_bytes().to_vec() }).await
    }

    pub async fn raw(&self, call: Call<'_>) -> Reply {
        http(self.port(), call).await.expect("reply")
    }

    /// A vote, and until the door knows it.
    async fn decide(&self, lab: &Lab, tool: &str, arguments: Value) {
        lab.decide(tool, arguments).await;
        lab.ready(0, &self.key, 60).await;
    }

    async fn until_status(&self, id: &str, status: &str) {
        until(status, 120, async || {
            let r = self.call("GET", &format!("/v1/requests/{id}/status"), "").await;
            let said: Value = serde_json::from_slice(&r.body).map_err(|e| e.to_string())?;
            if said["status"] == status { Ok(Some(())) } else { Err(said.to_string()) }
        })
        .await;
    }

    pub async fn answer(&self, id: &str, text: Option<&str>, json: Option<Value>) {
        match &self.dao {
            Dao::Fake(d) => drop(d.answer_with(id, text, json)),
            Dao::Real { lab, .. } => {
                let json = json.map(|j| j.to_string());
                self.decide(lab, "consulate_answer", json!({"request": id, "text": text, "json": json})).await;
                self.until_status(id, "answered").await;
            }
        }
    }

    pub async fn discard(&self, id: &str) {
        match &self.dao {
            Dao::Fake(d) => d.discard(id),
            Dao::Real { lab, .. } => {
                self.decide(lab, "consulate_discard", json!({"request": id})).await;
                self.until_status(id, "discarded").await;
            }
        }
    }

    /// The members agree to a withdrawal; real ones do so by themselves.
    pub async fn withdraw(&self, id: &str) {
        match &self.dao {
            Dao::Fake(d) => d.withdraw(id),
            Dao::Real { .. } => self.until_status(id, "withdrawn").await,
        }
    }

    pub async fn message(&self, about: Option<&str>, text: Option<&str>, json: Option<Value>) {
        match &self.dao {
            Dao::Fake(d) => drop(d.message_with(about, text, json)),
            Dao::Real { lab, id } => {
                let listed = async || {
                    let r = self.call("GET", "/v1/queue", "").await;
                    let v: Value = serde_json::from_slice(&r.body).expect("queue");
                    v["entries"].as_array().map_or(0, Vec::len)
                };
                let before = listed().await;
                let json = json.map(|j| j.to_string());
                self.decide(lab, "consulate_send", json!({"key": id, "about": about, "text": text, "json": json})).await;
                until("message", 120, async || Ok((listed().await > before).then_some(()))).await;
            }
        }
    }

    pub async fn limit(&self, l: Limits) {
        match &self.dao {
            Dao::Fake(d) => d.set_limits(fake::Limits {
                open: l.open,
                bytes: l.bytes,
                per_minute: l.per_minute,
                per_hour: 1000,
                polls_per_minute: l.polls,
            }),
            Dao::Real { lab, id } => self.decide(lab, "consulate_key_edit", json!({"key": id, "limits": l.json()})).await,
        }
    }

    pub async fn mode(&self, mode: Mode) {
        match &self.dao {
            Dao::Fake(d) => d.set_mode(mode),
            Dao::Real { lab, .. } => {
                let value = match mode {
                    Mode::On => "on",
                    Mode::Paused => "paused",
                    Mode::Off => "off",
                };
                self.decide(lab, "consulate_mode", json!({"value": value})).await;
            }
        }
    }

    /// Returns the key before.
    pub async fn renew(&mut self, overlap: Duration) -> String {
        let new = match &self.dao {
            Dao::Fake(d) => {
                self.renewals += 1;
                d.renew(&key(self.renewals), overlap);
                key(self.renewals)
            }
            Dao::Real { lab, id } => {
                lab.decide("consulate_key_renew", json!({"key": id, "overlap_secs": overlap.as_secs()})).await;
                let new = lab.reveal(id).await;
                lab.ready(0, &new, 60).await;
                new
            }
        };
        std::mem::replace(&mut self.key, new)
    }

    pub async fn pass(&self, time: Duration) {
        match &self.dao {
            Dao::Fake(d) => d.advance(time),
            Dao::Real { .. } => tokio::time::sleep(time).await,
        }
    }

    /// How long closed requests stay.
    pub async fn keep(&self, time: Duration) {
        match &self.dao {
            Dao::Fake(d) => d.set_retention(time),
            Dao::Real { lab, .. } => {
                self.decide(lab, "consulate_settings", json!({"retention_secs": time.as_secs()})).await;
            }
        }
    }

    /// Without the seats it needs to know that nothing else was decided.
    pub async fn alone(&mut self, alone: bool) {
        match &mut self.dao {
            Dao::Fake(d) => d.set_synced(!alone),
            Dao::Real { lab, .. } if alone => {
                let start = std::time::Instant::now();
                lab.stop(1).await;
                lab.refuses(0, &self.key, 900).await;
                eprintln!("door stops {} s after the other seat", start.elapsed().as_secs());
            }
            Dao::Real { lab, .. } => {
                lab.start(1);
                let took = lab.ready(0, &self.key, 900).await;
                eprintln!("door serves {} s after the other seat is back", took.as_secs());
            }
        }
    }

    pub async fn revoke(&self) {
        match &self.dao {
            Dao::Fake(d) => d.revoke(),
            Dao::Real { lab, id } => drop(lab.decide("consulate_key_revoke", json!({"key": id})).await),
        }
    }
}
