//! Which part goes to Telegram next, and what follows from its words. No I/O.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use super::Pace;
use crate::store::{OutboxRecord, PartMark, TelegramId};
use crate::telegram::Error;

/// Telegram takes about 30 messages a second from one bot.
const EACH_SECOND: usize = 30;
const SECOND: Duration = Duration::from_secs(1);
/// Longer waits than this are cut; asking early only gives another 429.
const WAIT_MAX: Duration = Duration::from_secs(24 * 3600);
/// How long the order of the last messages counts.
const CHAT_KEPT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Next {
    Go { id: String, index: usize, chat: TelegramId },
    /// `None`: until something is stored or a message has arrived.
    Wait(Option<Instant>),
}

/// What the loop has to store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mark {
    Sent(i64),
    /// Certainly not sent.
    Again(Duration),
    Fail { left: bool },
    Uncertain,
}

/// All of it may be forgotten by a restart: Telegram says 429 again.
#[derive(Debug)]
pub(super) struct Sends {
    pace: Pace,
    /// No message to them before then.
    chats: HashMap<TelegramId, Instant>,
    /// With the wave their send belongs to.
    flying: HashMap<TelegramId, u64>,
    recent: VecDeque<Instant>,
    until: Option<Instant>,
    /// Waves in a row that Telegram did not get, take or answer. While there are any, one
    /// send at a time tries.
    failures: u32,
    wave: u64,
}

impl Sends {
    pub fn new(pace: Pace) -> Sends {
        Sends {
            pace,
            chats: HashMap::new(),
            flying: HashMap::new(),
            recent: VecDeque::new(),
            until: None,
            failures: 0,
            wave: 0,
        }
    }

    /// `outgoing` oldest first. Nothing goes to a customer outside `active`.
    pub fn next(&mut self, outgoing: &[OutboxRecord], active: &HashSet<TelegramId>, now: Instant) -> Next {
        if self.flying.len() >= EACH_SECOND || (self.failures > 0 && !self.flying.is_empty()) {
            return Next::Wait(None);
        }
        while self.recent.front().is_some_and(|at| now.saturating_duration_since(*at) >= SECOND) {
            self.recent.pop_front();
        }
        let full = self.recent.len().checked_sub(EACH_SECOND).map(|over| self.recent[over] + SECOND);
        let all = self.until.max(full);
        let mut heads = heads(outgoing);
        heads.retain(|(o, _)| active.contains(&o.chat_id) && !self.flying.contains_key(&o.chat_id));
        // stable: the oldest answer first among those never served
        heads.sort_by_key(|(o, _)| self.chats.get(&o.chat_id));
        let Some((o, index)) = heads.first() else { return Next::Wait(None) };
        match self.chats.get(&o.chat_id).copied().max(all) {
            Some(until) if now < until => Next::Wait(Some(until)),
            _ => Next::Go { id: o.id.clone(), index: *index, chat: o.chat_id },
        }
    }

    pub fn begun(&mut self, chat: TelegramId, now: Instant) {
        self.recent.push_back(now);
        self.flying.insert(chat, self.wave);
    }

    pub fn ended(&mut self, chat: TelegramId, result: &Result<i64, Error>, now: Instant) -> Mark {
        let wave = self.flying.remove(&chat).unwrap_or(self.wave);
        self.chats.retain(|_, until| now.saturating_duration_since(*until) < CHAT_KEPT);
        let mut pause = self.pace.chat;
        let mark = match result {
            Ok(id) => Mark::Sent(*id),
            Err(Error::Rejected { .. }) => Mark::Fail { left: false },
            Err(Error::Blocked) => Mark::Fail { left: true },
            Err(Error::RetryAfter(told)) => {
                pause = pause.max((*told).min(WAIT_MAX));
                Mark::Again(pause)
            }
            // each further try could make one more answer uncertain
            Err(Error::MaybeSent(_)) => {
                self.failed(wave, now);
                Mark::Uncertain
            }
            Err(Error::NotSent(_) | Error::BadToken | Error::Conflict) => Mark::Again(self.failed(wave, now)),
        };
        if !matches!(result, Err(Error::MaybeSent(_) | Error::NotSent(_) | Error::BadToken | Error::Conflict)) {
            (self.failures, self.until) = (0, None);
        }
        self.chats.insert(chat, now + pause);
        mark
    }

    fn failed(&mut self, wave: u64, now: Instant) -> Duration {
        // what flew together is one failure
        if wave == self.wave {
            self.wave += 1;
            self.failures += 1;
            self.until = Some(now + self.pace.backoff(self.failures));
        }
        self.pace.backoff(self.failures)
    }
}

/// The part each customer gets next.
fn heads(outgoing: &[OutboxRecord]) -> Vec<(&OutboxRecord, usize)> {
    let mut held = HashSet::new();
    let mut heads = Vec::new();
    for o in outgoing {
        if held.contains(&o.chat_id) {
            continue;
        }
        let next = o.next_part();
        heads.extend(next.map(|i| (o, i)));
        // a last part in doubt has nothing behind it that a later answer could overtake
        if next.is_some() || o.has_pending() || o.parts.iter().any(|p| p.mark == PartMark::Sending) {
            held.insert(o.chat_id);
        }
    }
    heads
}
