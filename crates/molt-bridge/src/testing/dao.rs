//! One DAO seat with a hand-driven clock.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use ed25519_dalek::{Signature, VerifyingKey};
use zeroize::Zeroizing;

use crate::bridge::*;
use crate::store::{hex, Private};
use AdmissionState as A;
use BridgeRefusal as No;
use CustomerState as C;
use DeliveryState as D;
use EventResult as E;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Bots, Customers, Contact, Redeem, Events, Actions, Action, Report, File, Upload,
    /// Not counted among the calls; a fault can be set at it.
    FilesMax,
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub open: usize,
    pub bytes: usize,
    pub per_min: usize,
    pub per_hour: usize,
}

type Known = BTreeSet<(String, Option<u32>)>;

pub struct FakeDao(Mutex<State>);

thread_local! {
    static AT_LOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

/// Called at every look at a reply made on this thread, before the DAO answers; `None` ends it.
pub fn at_look(then: Option<Box<dyn FnMut()>>) {
    AT_LOOK.set(then);
}

#[derive(Default, Clone)]
struct State {
    rid: String,
    key: String,
    now: u64,
    gate: u64,
    resting: bool,
    seats: Option<(u32, u32)>,
    unheard: bool,
    said_ended: std::collections::HashSet<String>,
    bots: BTreeMap<String, Bot>,
    invites: BTreeMap<String, Invite>,
    requests: BTreeMap<(String, String), Operation>,
    customers: BTreeMap<String, Customer>,
    replies: Vec<Reply>,
    faults: VecDeque<Error>,
    unreadable: std::collections::HashSet<String>,
    asks: Option<std::time::Duration>,
    fault_at: Option<(Call, Error)>,
    budgets: Option<(u32, u32)>,
    /// The most bytes of an upload; `None` is what a key has that nothing was voted for.
    files_max: Option<u64>,
    /// The customer who is blocked while the next file of a reply is on its way to the bridge.
    block_at_file: Option<String>,
    /// The machine named for every bot right after the DAO gave the next file.
    machine_at_file: Option<String>,
    /// A file is a tenth of a second on its way.
    slow_file: bool,
    /// The answer about the size of files is on its way for one more turn of the runtime.
    slow_size: bool,
    /// Uploads by digest, and when they came.
    uploads: BTreeMap<String, (Vec<u8>, u64)>,
    /// Files of events taken: customer, name, bytes.
    taken: Vec<(String, String, Vec<u8>)>,
    /// Events taken: customer, text, the word for what was left out, and the count of files.
    told: Vec<(String, Option<String>, Option<String>, usize)>,
    looked: Vec<String>,
    calls: Vec<Call>,
    broken: bool,
    repeat_page: bool,
    clock_expiry: bool,
    // A missing prerequisite is a bridge error only if neither node has it.
    known: Arc<Mutex<Known>>,
}

#[derive(Clone)]
struct Bot {
    provider: String,
    account: String,
    secret: Zeroizing<[u8; 32]>,
    key: String,
    pk: String,
    paused: bool,
    ended: bool,
}

impl Bot {
    fn context(&self, chat: &Private) -> String {
        context_id(&self.secret, &self.provider, &self.account, chat.expose())
    }
}

#[derive(Clone, Default)]
struct Operation {
    requests: Vec<(Redemption, String)>,
    declined: bool,
}

#[derive(Clone)]
struct Invite {
    bot: String,
    code: Private,
    until: u64,
    closed: Option<(u64, A)>,
}

#[derive(Clone)]
struct Customer {
    bot: String,
    listed: Option<Private>,
    context: Option<String>,
    gen: u32,
    state: C,
    out: u64,
    hold: Option<u64>,
    limits: Limits,
    contact: Option<Contact>,
    events: BTreeMap<String, Intake>,
}

impl Customer {
    fn new(bot: &str, context: Option<String>, state: C, out: u64) -> Self {
        Self {
            bot: bot.into(), listed: None, context, gen: 1, state, out, hold: None, contact: None, events: BTreeMap::new(),
            limits: Limits { open: 3, bytes: 65_536, per_min: 5, per_hour: 20 },
        }
    }
}

#[derive(Clone)]
struct Intake {
    at: u64,
    open: bool,
    contents: BTreeSet<String>,
}

#[derive(Clone)]
struct Reply {
    id: String,
    customer: String,
    gen: u32,
    text: Private,
    until: Option<u64>,
    out: u64,
    expired: bool,
    reports: Vec<Receipt>,
    answers: Vec<String>,
    /// Name, mime and bytes.
    files: Vec<(String, String, Vec<u8>)>,
    /// Files the DAO no longer gives, and files it gives other bytes for, by their place.
    gone: BTreeSet<usize>,
    spoiled: BTreeSet<usize>,
}

fn code(code: &Private) -> Private {
    Private::new(code_hash(&decode(code.expose()).expect("checked code")))
}

fn malformed(why: &'static str) -> No {
    No::Malformed { why: Private::new(why) }
}

impl FakeDao {
    pub fn new(rid: &str, key: &str) -> Self {
        Self(Mutex::new(State { rid: rid.into(), key: key.into(), ..State::default() }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("DAO state")
    }

    pub fn node(&self) -> Self {
        Self(Mutex::new(self.state().clone()))
    }

    pub fn catch_up(&self, source: &Self) {
        let mut newer = source.state().clone();
        let mut local = self.state();
        newer.clock_expiry = local.clock_expiry;
        for (key, op) in &local.requests {
            let target = newer.requests.entry(key.clone()).or_default();
            target.declined |= op.declined;
            for request in &op.requests {
                if !target.requests.contains(request) { target.requests.push(request.clone()); }
            }
        }
        for r in &local.replies {
            let Some(target) = newer.replies.iter_mut().find(|x| x.id == r.id) else {
                newer.replies.push(r.clone());
                continue;
            };
            target.expired |= r.expired;
            for x in &r.reports {
                if !target.reports.iter().any(|y| y.digest == x.digest) {
                    target.insert(x.clone());
                }
            }
        }
        newer.broken |= local.broken;
        newer.calls = std::mem::take(&mut local.calls);
        newer.faults = std::mem::take(&mut local.faults);
        *local = newer;
    }

    pub fn bot(&self, bot: &str, account: &str, secret: [u8; 32], key: &str, pk: &str) {
        self.bot_of("telegram", bot, account, secret, key, pk);
    }

    pub fn bot_of(&self, provider: &str, bot: &str, account: &str, secret: [u8; 32], key: &str, pk: &str) {
        self.state().bots.insert(bot.into(), Bot {
            provider: provider.into(), account: account.into(), secret: Zeroizing::new(secret), key: key.into(), pk: pk.into(),
            paused: false, ended: false,
        });
    }

    /// The caller's key has another secret or is another key: the old one is refused, its bots are the new one's.
    /// The door answers for another DAO from now on.
    pub fn set_rid(&self, rid: &str) {
        self.state().rid = rid.into();
    }

    pub fn rekey(&self, key: &str) {
        let mut s = self.state();
        let old = std::mem::replace(&mut s.key, key.into());
        s.bots.values_mut().filter(|b| b.key == old).for_each(|b| b.key = key.into());
    }

    pub fn machine(&self, bot: &str, key: &str, pk: &str) {
        let mut s = self.state();
        let b = s.bots.get_mut(bot).expect("known bot");
        b.key = key.into();
        b.pk = pk.into();
    }

    pub fn use_clock_for_begun(&self) {
        self.state().clock_expiry = true;
    }

    pub fn advance(&self, secs: u64) {
        let mut s = self.state();
        s.now += secs;
        if !s.resting {
            s.gate += secs;
        }
    }

    /// How many seats hold the latest report of a begun reply, of how many it takes.
    pub fn seats(&self, have: u32, need: u32) {
        self.state().seats = Some((have, need));
    }

    /// The node asked holds a reply's results and not yet its beginning.
    pub fn unheard(&self, on: bool) {
        self.state().unheard = on;
    }

    /// An earlier machine said this reply ended, and its beginning is not that machine's: a person decides.
    pub fn said_ended(&self, action: &str) {
        self.state().said_ended.insert(action.into());
    }

    pub fn rest(&self, on: bool) {
        self.state().resting = on;
    }

    pub fn pause(&self, bot: &str, on: bool) {
        self.state().bots.get_mut(bot).expect("known bot").paused = on;
    }

    pub fn end_bot(&self, bot: &str) {
        self.state().bots.get_mut(bot).expect("known bot").ended = true;
    }

    pub fn repeat_page(&self) {
        self.state().repeat_page = true;
    }

    pub fn import(&self, bot: &str, chat: i64, state: C) {
        let mut s = self.state();
        let context = s.bots[bot].context(&Private::new(chat.to_string()));
        s.customers.insert(customer_id(bot, &context), Customer::new(bot, None, state, 0));
    }

    /// A customer the members named by their address: the DAO tells it to the bridge, which has no contact yet.
    pub fn list(&self, bot: &str, address: &str) -> String {
        let mut s = self.state();
        let context = s.bots[bot].context(&Private::new(address));
        let id = customer_id(bot, &context);
        let customer = Customer { listed: Some(Private::new(address)), ..Customer::new(bot, Some(context), C::Active, 0) };
        s.customers.insert(id.clone(), customer);
        id
    }

    /// The contact the DAO holds for the customer.
    pub fn contact_of(&self, customer: &str) -> Option<Contact> {
        self.state().customers[customer].contact.clone()
    }

    pub fn invite(&self, bot: &str, invite: &str, raw: &Private, until: u64) {
        let mut s = self.state();
        let code = code(raw);
        assert!(until > s.now && !s.invites.contains_key(invite) && !s.invites.values().any(|i| i.code == code));
        s.invites.insert(invite.into(), Invite { bot: bot.into(), code, until, closed: None });
    }

    pub fn end_invite(&self, id: &str) {
        let mut s = self.state();
        let out = s.gate + 600;
        let i = s.invites.get_mut(id).expect("known invitation");
        assert!(i.closed.is_none());
        i.closed = Some((out, A::Ended));
    }

    /// The operations of the bot's redemptions, decided or not.
    pub fn pending(&self, bot: &str) -> Vec<String> {
        self.state().requests.keys().filter(|(b, _)| b == bot).map(|(_, op)| op.clone()).collect()
    }

    /// How many events of the customer the DAO holds.
    pub fn heard(&self, customer: &str) -> usize {
        self.state().customers.get(customer).map_or(0, |c| c.events.len())
    }

    /// How often the reply was asked about.
    pub fn looks(&self, id: &str) -> usize {
        self.state().looked.iter().filter(|x| *x == id).count()
    }

    pub fn decline(&self, bot: &str, op: &str) {
        self.state().requests.get_mut(&(bot.into(), op.into())).expect("pending redemption").declined = true;
    }

    pub fn admit(&self, bot: &str, op: &str) {
        let mut s = self.state();
        let held = &s.requests[&(bot.into(), op.into())];
        let b = &s.bots[bot];
        let Some((r, _)) = held.requests.iter().find(|(_, pk)| *pk == b.pk) else { return };
        if held.requests.iter().any(|(other, _)| other != r) { return; }
        let context = b.context(&r.context);
        let id = customer_id(bot, &context);
        let i = &s.invites[&r.invite];
        assert!(!held.declined && !b.paused && !s.resting && i.closed.is_none() && s.now < i.until && i.code == code(&r.code));
        let gen = s.customers.get(&id).map_or(1, |c| {
            assert_eq!(c.state, C::Ended);
            c.gen + 1
        });
        assert_eq!(gen, r.gen);
        let invite = r.invite.clone();
        let out = s.gate + 600;
        s.invites.get_mut(&invite).expect("open invitation").closed = Some((out, A::Used));
        let c = s.customers.entry(id).or_insert_with(|| Customer::new(bot, Some(context), C::Active, out));
        c.gen = gen;
        c.state = C::Active;
        c.out = out;
    }

    pub fn limits(&self, customer: &str, limits: Limits) {
        self.state().customers.get_mut(customer).expect("known customer").limits = limits;
    }

    pub fn hold(&self, customer: &str, secs: u64) {
        assert!((1..=3 * 86_400).contains(&secs));
        let mut s = self.state();
        let until = s.now + secs;
        s.customers.get_mut(customer).expect("known customer").hold = Some(until);
    }

    pub fn release(&self, customer: &str) {
        self.state().customers.get_mut(customer).expect("known customer").hold = None;
    }

    pub fn block(&self, customer: &str) {
        self.close(customer, C::Blocked);
    }

    pub fn end(&self, customer: &str) {
        self.close(customer, C::Ended);
    }

    fn close(&self, customer: &str, state: C) {
        let mut s = self.state();
        let c = s.customers.get_mut(customer).expect("known customer");
        for event in c.events.values_mut() {
            event.open = false;
        }
        c.state = state;
        if state == C::Ended { c.contact = None; }
        c.hold = None;
    }

    pub fn bring_back(&self, customer: &str) {
        let mut s = self.state();
        let out = s.gate + 600;
        let c = s.customers.get_mut(customer).expect("known customer");
        assert_eq!(c.state, C::Blocked);
        c.state = C::Active;
        c.gen += 1;
        c.out = out;
        c.hold = None;
    }

    pub fn reply(&self, customer: &str, text: &str, until: u64) -> String {
        let mut s = self.state();
        assert!(until > s.now && until - s.now <= REPLY_WAIT_MAX);
        let c = &s.customers[customer];
        assert_eq!(c.state, C::Active);
        let id = format!("{:064x}", u64::MAX - s.replies.len() as u64);
        let r = Reply { id: id.clone(), customer: customer.into(), gen: c.gen, text: Private::new(text),
            until: Some(until), out: s.gate + 600, expired: false, reports: Vec::new(), answers: Vec::new(), files: Vec::new(),
            gone: BTreeSet::new(), spoiled: BTreeSet::new() };
        s.replies.push(r);
        id
    }

    /// A reply with files, with a text or alone (`text` empty).
    pub fn reply_files(&self, customer: &str, text: &str, files: &[(&str, &str, &[u8])], until: u64) -> String {
        let id = self.reply(customer, text, until);
        let mut s = self.state();
        let r = s.replies.iter_mut().find(|r| r.id == id).expect("made");
        r.files = files.iter().map(|(name, mime, bytes)| (name.to_string(), mime.to_string(), bytes.to_vec())).collect();
        id
    }

    /// The file at `place` of a reply is given no more (`gone`), or with other bytes than its digest names.
    pub fn file_fault(&self, id: &str, place: usize, gone: bool) {
        let mut s = self.state();
        let r = s.replies.iter_mut().find(|r| r.id == id).expect("reply");
        if gone { r.gone.insert(place) } else { r.spoiled.insert(place) };
    }

    /// `customer` is blocked right after the DAO gave the next file.
    pub fn block_at_file(&self, customer: &str) {
        self.state().block_at_file = Some(customer.into());
    }

    /// Another machine is named for every bot right after the DAO gave the next file.
    pub fn machine_at_file(&self, pk: &str) {
        self.state().machine_at_file = Some(pk.into());
    }

    pub fn slow_file(&self, on: bool) {
        self.state().slow_file = on;
    }

    pub fn slow_size(&self, on: bool) {
        self.state().slow_size = on;
    }

    /// The most bytes of a file the key may bring.
    pub fn set_files_max(&self, bytes: u64) {
        self.state().files_max = Some(bytes);
    }

    /// The events taken from `customer`: text, the word for what was left out with its why, and the count of files.
    pub fn told(&self, customer: &str) -> Vec<(Option<String>, Option<String>, usize)> {
        self.state().told.iter().filter(|t| t.0 == customer).map(|t| (t.1.clone(), t.2.clone(), t.3)).collect()
    }

    /// The files of events taken from `customer`: name and bytes.
    pub fn files_of(&self, customer: &str) -> Vec<(String, Vec<u8>)> {
        self.state().taken.iter().filter(|t| t.0 == customer).map(|t| (t.1.clone(), t.2.clone())).collect()
    }

    /// The messenger's ids of the customer's messages a reply answers.
    pub fn answers(&self, id: &str, references: &[&str]) {
        let mut s = self.state();
        s.replies.iter_mut().find(|r| r.id == id).expect("known reply").answers = references.iter().map(|r| r.to_string()).collect();
    }

    pub fn discard(&self, id: &str) {
        let mut s = self.state();
        s.customers.values_mut().find_map(|c| c.events.get_mut(id)).expect("known event").open = false;
    }

    pub fn displace(&self, id: &str) {
        self.state().replies.iter_mut().find(|r| r.id == id).expect("known reply").until = None;
    }

    pub fn budgets(&self, polls_per_min: u32, checks_per_min: u32) {
        self.state().budgets = Some((polls_per_min, checks_per_min));
    }

    pub fn fault(&self, error: Error) {
        self.state().faults.push_back(error);
    }

    /// The refusals of the DAO name a wait of `secs`.
    pub fn asks_to_wait(&self, secs: u64) {
        self.state().asks = Some(std::time::Duration::from_secs(secs));
    }

    /// Every look at this reply gives an answer that does not read.
    pub fn unreadable(&self, id: &str) {
        self.state().unreadable.insert(id.into());
    }

    pub fn readable(&self, id: &str) {
        self.state().unreadable.remove(id);
    }

    /// Every call of this kind fails so from now on.
    pub fn fault_at(&self, call: Call, error: Error) {
        self.state().fault_at = Some((call, error));
    }

    pub fn no_fault(&self) {
        self.state().fault_at = None;
    }

    pub(super) fn takes(&self, key: &str) -> bool {
        self.state().key == key
    }

    pub fn calls(&self) -> Vec<Call> {
        self.state().calls.clone()
    }

    pub fn broken(&self) -> bool {
        self.state().broken
    }

    fn call<T>(&self, call: Call, run: impl FnOnce(&mut State) -> Result<T, No>) -> Result<T, Error> {
        let mut s = self.state();
        s.calls.push(call);
        if let Some((_, e)) = s.fault_at.clone().filter(|(at, _)| *at == call) { return Err(e); }
        let lost = match s.faults.pop_front() {
            Some(Error::MaybeSent) => true,
            Some(e) => return Err(e),
            None => false,
        };
        let result = if call != Call::Report && !s.bots.values().any(|b| b.key == s.key) {
            Err(No::NoBridge)
        } else {
            run(&mut s)
        };
        s.broken |= matches!(result, Err(No::Malformed { .. } | No::Machine))
            || (call != Call::Report && matches!(result, Err(No::Conflict)));
        if lost { Err(Error::MaybeSent) } else { result.map_err(Error::Refused) }
    }
}

impl State {
    fn own(&self, bot: &str) -> Result<&Bot, No> {
        self.bots.get(bot).filter(|b| b.key == self.key).ok_or(No::NotYourBot)
    }

    fn verify<T: Signed>(&self, provider: &str, m: &ByMachine<T>) -> Result<(), No> {
        let bytes = m.said.signed_as(provider, &self.rid).map_err(malformed)?;
        let pk = VerifyingKey::from_bytes(&decode(&m.pk).ok_or(No::Machine)?).map_err(|_| No::Machine)?;
        let sig = Signature::from_bytes(&decode(&m.sig).ok_or(No::Machine)?);
        pk.verify_strict(&bytes, &sig).map_err(|_| No::Machine)
    }

    fn check<T: Signed>(&self, bot: &str, m: &ByMachine<T>) -> Result<&Bot, No> {
        let b = self.own(bot)?;
        if b.pk != m.pk {
            return Err(No::Machine);
        }
        self.verify(&b.provider, m)?;
        Ok(b)
    }

    fn admission(&self, r: &Redemption, declined: bool) -> Result<A, No> {
        let context = self.bots[&r.bot].context(&r.context);
        let customer = self.customers.get(&customer_id(&r.bot, &context));
        if let Some(c) = customer.filter(|c| c.state != C::Ended) {
            return Ok(if self.gate < c.out { A::Pending }
                else if c.state == C::Active { A::Admitted { generation: c.gen } } else { A::Blocked });
        }
        let Some(i) = self.invites.get(&r.invite) else { return Ok(A::WrongCode) };
        if i.bot != r.bot || i.code != code(&r.code) {
            return Ok(A::WrongCode);
        }
        let gen = customer.map_or(1, |c| c.gen.saturating_add(1));
        Ok(match i.closed {
            Some((out, _)) if self.gate < out => A::Pending,
            Some((_, state)) => state,
            None if self.now >= i.until => A::Expired,
            None if r.gen != gen => return Err(No::WrongGen { gen }),
            None if declined => A::Declined,
            None => A::Pending,
        })
    }
}

impl Dao for FakeDao {
    fn rest(&self) -> Option<std::time::Duration> {
        self.state().asks
    }

    async fn bots(&self) -> Result<Bots, Error> {
        self.call(Call::Bots, |s| {
            let bots = s.bots.iter().filter(|(_, b)| b.key == s.key).map(|(id, b)| {
                let open = s.invites.iter().filter(|(_, i)| i.bot == *id && i.closed.is_none() && i.until > s.now);
                BotRow {
                    bot: id.clone(), provider: b.provider.clone(), account: b.account.clone(), pk: b.pk.clone(),
                    state: if b.ended { BotState::Ended } else if b.paused || s.resting { BotState::Paused }
                        else { BotState::On },
                    secret: Some(Private::new(hex(&*b.secret))),
                    invites: open.map(|(id, i)| InviteRow {
                        invite: id.clone(), code: i.code.clone(), until: i.until,
                    }).collect(),
                }
            }).collect();
            let (polls_per_min, checks_per_min) = s.budgets.unwrap_or((60, 600));
            Ok(Bots { rid: s.rid.clone(), polls_per_min, checks_per_min, bots })
        })
    }

    async fn customers(&self, bot: &str, after: &str) -> Result<Page<CustomerRow>, Error> {
        self.call(Call::Customers, |s| {
            s.own(bot)?;
            let after = if s.repeat_page { "" } else { after };
            let rows = s.customers.iter().filter(|(id, c)| c.bot == bot && id.as_str() > after && c.out <= s.gate);
            let mut rows = rows.map(|(id, c)| CustomerRow {
                customer: id.clone(), context_id: c.context.clone(),
                context: c.contact.as_ref().map(|c| c.context.clone()).or_else(|| c.listed.clone()), generation: c.gen, state: c.state,
                held_until: c.hold.filter(|t| *t > s.now),
            });
            let page: Vec<_> = rows.by_ref().take(PAGE_MAX).collect();
            let next = rows.next().and(page.last()).map(|c| c.customer.clone());
            Ok(Page { rows: page, next })
        })
    }

    async fn redeem(&self, m: ByMachine<Redemption>) -> Result<A, Error> {
        self.call(Call::Redeem, |s| {
            s.check(&m.said.bot, &m)?;
            let r = m.said;
            let key = (r.bot.clone(), r.op.clone());
            let held = s.requests.get(&key);
            let state = s.admission(&r, held.is_some_and(|op| op.declined));
            let requests = held.map_or(&[][..], |op| op.requests.as_slice());
            let same = requests.iter().any(|(old, _)| *old == r);
            let other = requests.iter().any(|(old, _)| *old != r);
            let request = (r, m.pk);
            if state == Ok(A::Pending) && !requests.contains(&request) {
                s.requests.entry(key).or_default().requests.push(request);
            }
            if other && (!same || state == Ok(A::Pending)) { Err(No::OpReused) } else { state }
        })
    }

    async fn contact(&self, m: ByMachine<Contact>) -> Result<ContactResult, Error> {
        self.call(Call::Contact, |s| {
            let b = s.check(&m.said.bot, &m)?;
            let r = m.said;
            if r.at_ms > s.now.saturating_mul(1000).saturating_add(AHEAD_MS) {
                return Err(No::Ahead);
            }
            let (context, provider) = (b.context(&r.context), b.provider.clone());
            let c = s.customers.get_mut(&r.customer).filter(|c| c.state != C::Ended).ok_or(No::UnknownCustomer)?;
            if let Some(old) = &c.contact {
                if old.signed_as(&provider, &s.rid) == r.signed_as(&provider, &s.rid) {
                    return Ok(ContactResult::Stored);
                }
                if old.at_ms >= r.at_ms {
                    return Ok(ContactResult::Outdated { at_ms: old.at_ms });
                }
            }
            if c.bot != r.bot || customer_id(&r.bot, &context) != r.customer {
                return Err(malformed("wrong context"));
            }
            c.context = Some(context);
            c.contact = Some(r);
            Ok(ContactResult::Stored)
        })
    }

    async fn events(&self, events: Vec<ByMachine<Event>>) -> Result<Vec<E>, Error> {
        self.call(Call::Events, |s| {
            if !(1..=EVENTS_MAX).contains(&events.len()) {
                return Err(malformed("invalid event count"));
            }
            for m in &events {
                s.check(&m.said.bot, m)?;
            }
            let mut stuck = BTreeSet::new();
            Ok(events.into_iter().map(|m| {
                let e = m.said;
                if stuck.contains(&e.customer) {
                    return E::AfterEarlier;
                }
                let result = s.event(&e);
                if matches!(result, E::Limit { .. } | E::Held { .. } | E::Paused | E::FileMissing) {
                    stuck.insert(e.customer);
                }
                result
            }).collect())
        })
    }

    async fn actions(&self, bot: &str, after: Option<&str>) -> Result<Page<ActionRow>, Error> {
        self.call(Call::Actions, |s| {
            s.own(bot)?;
            let mut rows: Vec<_> = s.replies.iter().filter(|r| r.visible(s.gate) && s.customers[&r.customer].bot == bot)
                .collect();
            rows.sort_by_key(|r| (&r.customer, r.until.is_some()));
            let from = after.and_then(|id| rows.iter().position(|r| r.id == id)).map_or(0, |i| i + 1);
            let mut rows = rows.into_iter().skip(from).filter_map(|r| {
                let v = s.delivery(r, s.now);
                let stop = s.stop(r, &v);
                (!s.closed(&v)).then_some(ActionRow { action: v.action, customer: v.customer, state: v.state, stop, answers: v.answers, machine: v.machine.flatten() })
            });
            let page: Vec<_> = rows.by_ref().take(PAGE_MAX).collect();
            let next = rows.next().and(page.last()).map(|a| a.action.clone());
            Ok(Page { rows: page, next })
        })
    }

    async fn action(&self, id: &str) -> Result<ActionView, Error> {
        AT_LOOK.with_borrow_mut(|then| if let Some(then) = then { then() });
        if self.state().unreadable.contains(id) {
            self.state().looked.push(id.into());
            return Err(Error::MaybeSent);
        }
        self.call(Call::Action, |s| {
            s.looked.push(id.into());
            let r = s.replies.iter().find(|r| r.id == id && r.visible(s.gate)).ok_or(No::NotFound)?;
            let mut v = s.delivery(r, s.now);
            s.own(&v.bot).map_err(|_| No::NotFound)?;
            v.stop = s.stop(r, &v);
            if let Some(part) = v.next.filter(|p| r.doubt(&s.bots[&v.bot].pk, *p)) {
                v.results.insert(part, PartResult::Uncertain { reason: Private::new("") });
                v.next = None;
            }
            // no part is next while one is in doubt
            if r.begun_twice() || v.results.values().any(|x| matches!(x, PartResult::Uncertain { .. })) { v.next = None; }
            if s.unheard && v.parts.is_some() {
                (v.state, v.parts, v.begun, v.next) = (D::Begun, None, None, None);
                v.stop = Some(Stop::Seats { have: 0, need: 2 });
            }
            if s.said_ended.contains(id) && !s.closed(&v) {
                (v.state, v.stop, v.next) = (D::Uncertain, Some(Stop::Uncertain), None);
            }
            if v.stop.is_none() && !r.text.expose().is_empty() {
                v.text = Some(r.text.clone());
            }
            Ok(v)
        })
    }

    async fn file(&self, action: &str, sha256: &str, max: u64) -> Result<Vec<u8>, Error> {
        let slow = self.state().slow_file;
        let file = self.call(Call::File, |s| {
            let r = s.replies.iter().find(|r| r.id == action && r.visible(s.gate)).ok_or(No::NotFound)?;
            let v = s.delivery(r, s.now);
            s.own(&v.bot).map_err(|_| No::NotFound)?;
            if let Some(stop) = s.stop(r, &v) { return Err(No::Stopped { stop }); }
            let place = v.files.iter().position(|f| f.sha256 == sha256).filter(|i| !r.gone.contains(i)).ok_or(No::NotFound)?;
            let mut bytes = r.files[place].2.clone();
            if bytes.len() as u64 > max { return Err(No::TooLarge); }
            if r.spoiled.contains(&place) { bytes.iter_mut().for_each(|b| *b ^= 1); }
            if let Some(c) = s.block_at_file.take().and_then(|c| s.customers.get_mut(&c)) {
                c.events.values_mut().for_each(|e| e.open = false);
                (c.state, c.hold) = (C::Blocked, None);
            }
            if let Some(pk) = s.machine_at_file.take() {
                s.bots.values_mut().for_each(|b| b.pk.clone_from(&pk));
            }
            Ok(bytes)
        });
        if slow { tokio::time::sleep(std::time::Duration::from_millis(100)).await; }
        file
    }

    async fn upload(&self, bytes: Vec<u8>) -> Result<(), Error> {
        self.call(Call::Upload, |s| {
            if bytes.is_empty() { return Err(malformed("empty")); }
            if bytes.len() as u64 > s.files_max.unwrap_or(65_536).min(50_000_000) { return Err(No::TooLarge); }
            if s.resting { return Err(No::Busy); }
            let digest = hex(&<sha2::Sha256 as sha2::Digest>::digest(&bytes));
            s.uploads.insert(digest, (bytes, s.now));
            Ok(())
        })
    }

    async fn files_max(&self) -> Result<u64, Error> {
        let (max, slow) = {
            let mut s = self.state();
            s.calls.push(Call::FilesMax);
            if let Some((Call::FilesMax, e)) = s.fault_at.clone() { return Err(e); }
            (s.files_max.unwrap_or(65_536).min(50_000_000), s.slow_size)
        };
        if slow { tokio::task::yield_now().await; }
        Ok(max)
    }

    async fn report(&self, m: ByMachine<Report>) -> Result<ReportTold, Error> {
        self.call(Call::Report, |s| {
            let id = m.said.action.clone();
            let result = s.reported(m)?;
            let r = s.replies.iter().find(|r| r.id == id).ok_or(No::NotFound)?;
            Ok(ReportTold { result, stop: s.stop(r, &s.delivery(r, s.now)) })
        })
    }
}

impl State {
    fn reported(&mut self, m: ByMachine<Report>) -> Result<ReportResult, No> {
        let s = self;
        {
            let b = s.bots.get(&m.said.bot).filter(|b| !b.ended).ok_or(No::NotYourBot)?;
            // a report's bytes are the same for every provider
            s.verify("", &m)?;
            let r = s.replies.iter().position(|r| r.id == m.said.action && r.visible(s.gate)
                && s.customers[&r.customer].bot == m.said.bot);
            let past = r.is_some_and(|i| s.replies[i].beginnings().any(|x| x.pk == m.pk) && b.pk != m.pk);
            if !past && (b.key != s.key || b.pk != m.pk) {
                return Err(if b.key == s.key { No::Machine } else { No::NotYourBot });
            }
            let i = r.ok_or(No::NotFound)?;
            let r = &s.replies[i];
            let digest = m.said.content();
            if r.reports.iter().any(|x| x.digest == digest) {
                return Ok(ReportResult::Duplicate);
            }
            let at = if s.clock_expiry { s.now } else { m.said.at };
            let v = s.delivery(r, at);
            let step = m.said.step;
            let mut known = s.known.lock().expect("reports");
            let missing = |part| !known.contains(&(m.said.action.clone(), part));
            match &step {
                Step::Begun { .. } if s.said_ended.contains(&m.said.action) => return Err(No::Stopped { stop: Stop::Uncertain }),
                Step::Begun { .. } if r.begun() => {}
                Step::Begun { .. } if m.said.at > s.now + AHEAD_MS / 1000 => return Err(No::Ahead),
                Step::Begun { .. } => {
                    if let Some(stop) = s.begun_refused(r, at) {
                        return Err(No::Stopped { stop });
                    }
                }
                Step::Accepted { part, .. } | Step::Refused { part, .. } | Step::Uncertain { part, .. } => {
                    let Some(parts) = &v.parts else {
                        s.broken |= missing(None);
                        return Err(No::NotBegun);
                    };
                    if *part as usize >= parts.len() {
                        return Err(malformed("undeclared part"));
                    }
                    if let Some(part) = v.next.filter(|p| p < part) {
                        s.broken |= missing(Some(part));
                        return Err(No::PartBefore { part });
                    }
                }
                Step::Done => {
                    if !r.begun() {
                        s.broken |= missing(None);
                        return Err(No::NotBegun);
                    }
                    let doubt = || v.results.iter().find(|(_, x)| matches!(x, PartResult::Uncertain { .. })).map(|(p, _)| *p);
                    if let Some(part) = v.next.or_else(doubt) {
                        s.broken |= missing(Some(part));
                        return Err(No::PartBefore { part });
                    }
                }
                Step::Expired if r.begun() => {
                    s.broken = true;
                    return Err(No::Conflict);
                }
                Step::Expired | Step::Cancelled | Step::CustomerLeft => {}
            }
            let (rank, part) = position(&step);
            let contradicts = r.reports.iter().any(|x| {
                let (old, p) = position(&x.step);
                match rank {
                    1 => old == 1,
                    2..=4 => matches!(old, 2 | 3) && part == p,
                    _ => old > 4,
                }
            });
            if r.reports.iter().filter(|x| position(&x.step) == (rank, part)).count() >= 4 {
                return Err(No::Conflict);
            }
            if rank <= 4 {
                known.insert((m.said.action, (rank != 1).then_some(part)));
            }
            if rank == 1 {
                let (earlier, rest) = s.replies.split_at_mut(i);
                for old in earlier {
                    if old.customer == rest[0].customer && !old.begun() { old.expired = true; }
                }
            }
            let r = &mut s.replies[i];
            let at = m.said.at;
            r.insert(Receipt { step, at, digest, pk: m.pk });
            Ok(if contradicts { ReportResult::Contradicts } else { ReportResult::Stored })
        }
    }

    fn event(&mut self, e: &Event) -> E {
        let Some(c) = self.customers.get_mut(&e.customer) else { return E::UnknownCustomer };
        let id = e.id();
        let digest = e.digest(&self.bots[&e.bot].provider, &self.rid).expect("checked event");
        let held = c.events.get_mut(&id);
        if held.as_ref().is_some_and(|x| x.contents.contains(&digest)) {
            return E::Duplicate;
        }
        if self.gate < c.out || c.bot != e.bot || e.gen > c.gen || c.state == C::Ended {
            return E::UnknownCustomer;
        }
        if e.gen < c.gen || c.state != C::Active {
            return E::StaleGeneration;
        }
        if self.resting || self.bots[&e.bot].paused {
            return E::Paused;
        }
        if let Some(until) = c.hold.filter(|t| *t > self.now) {
            return E::Held { until };
        }
        let limits = c.limits;
        let size = e.text.as_ref().map_or(0, |t| t.expose().len()) as u64 + e.files.iter().map(|f| f.size).sum::<u64>();
        if size > limits.bytes as u64 {
            return E::TooLarge;
        }
        let now = self.now;
        let here = |f: &File| self.uploads.get(&f.sha256).is_some_and(|(bytes, at)| f.holds(bytes) && now < at + 3600);
        if !e.files.iter().all(here) {
            return E::FileMissing;
        }
        let files: Vec<_> = e.files.iter().map(|f| (e.customer.clone(), f.name.expose().to_owned(), self.uploads[&f.sha256].0.clone())).collect();
        if let Some(x) = held {
            if !x.open {
                return E::Conflict;
            }
            x.contents.insert(digest);
            if x.contents.len() > 4 {
                x.contents.pop_last();
            }
            return E::Conflict;
        }
        if c.events.values().filter(|x| x.open).count() >= limits.open {
            return E::Limit { retry_after: 60 };
        }
        let wait = |span, max| {
            let mut times: Vec<_> = c.events.values().map(|x| x.at + span).filter(|t| *t > self.now).collect();
            times.sort_unstable();
            times.len().checked_sub(max).map(|i| times.get(i).map_or(1, |t| t - self.now))
        };
        if let Some(retry_after) = wait(60, limits.per_min).max(wait(3600, limits.per_hour)) {
            return E::Limit { retry_after };
        }
        c.context.get_or_insert_with(|| e.context_id.clone());
        c.events.insert(id, Intake { at: self.now, open: true, contents: BTreeSet::from([digest]) });
        self.taken.extend(files);
        let omitted = e.omitted.iter().chain(&e.omitted_why).cloned().reduce(|kind, why| format!("{kind}: {why}"));
        self.told.push((e.customer.clone(), e.text.as_ref().map(|t| t.expose().to_owned()), omitted, e.files.len()));
        E::Stored
    }
}

#[derive(Clone)]
struct Receipt {
    pk: String,
    step: Step,
    at: u64,
    digest: String,
}

fn position(step: &Step) -> (u8, u32) {
    match step {
        Step::Begun { .. } => (1, 0),
        Step::Accepted { part, .. } => (2, *part),
        Step::Refused { part, .. } => (3, *part),
        Step::Uncertain { part, .. } => (4, *part),
        Step::Done => (5, 0),
        Step::Cancelled => (6, 0),
        Step::Expired => (7, 0),
        Step::CustomerLeft => (8, 0),
    }
}

impl Reply {
    fn insert(&mut self, receipt: Receipt) {
        let key = (position(&receipt.step), receipt.at, &receipt.digest);
        let index = self.reports.partition_point(|x| (position(&x.step), x.at, &x.digest) < key);
        self.reports.insert(index, receipt);
    }

    fn beginnings(&self) -> impl Iterator<Item = &Receipt> {
        self.reports.iter().take_while(|x| matches!(x.step, Step::Begun { .. }))
    }

    fn begun(&self) -> bool {
        self.beginnings().next().is_some()
    }

    fn begun_twice(&self) -> bool {
        self.beginnings().nth(1).is_some()
    }

    /// Who told what comes before a part may have sent it: another machine than the present one leaves a doubt.
    fn doubt(&self, current: &str, part: u32) -> bool {
        match part.checked_sub(1) {
            None => self.beginnings().any(|b| b.pk != current),
            Some(before) => self.reports.iter().find(|x| matches!(position(&x.step), (2 | 3, i) if i == before))
                .is_some_and(|x| x.pk != current),
        }
    }

    fn visible(&self, gate: u64) -> bool {
        self.begun() || (self.until.is_some() && self.out <= gate)
    }
}

impl State {
    fn delivery(&self, r: &Reply, at: u64) -> ActionView {
        let mut parts = None;
        let mut results = BTreeMap::new();
        let mut contradicted = r.begun_twice();
        let mut end = None;
        // Reports are in DAO order, firm results first and accepted before refused.
        for x in &r.reports {
            let mut firm = |part, result| {
                contradicted |= results.contains_key(&part);
                results.entry(part).or_insert(result);
            };
            match &x.step {
                Step::Begun { parts: p } => { parts.get_or_insert_with(|| p.clone()); }
                Step::Accepted { part, reference } => firm(*part, PartResult::Accepted { reference: reference.clone() }),
                Step::Refused { part, reason } => firm(*part, PartResult::Refused { reason: reason.clone() }),
                Step::Uncertain { part, reason } => {
                    results.entry(*part).or_insert_with(|| PartResult::Uncertain { reason: reason.clone() });
                }
                step => {
                    contradicted |= end.is_some();
                    end = Some(match step {
                        Step::CustomerLeft => D::CustomerLeft,
                        Step::Cancelled => D::Cancelled,
                        Step::Expired if end != Some(D::Cancelled) => D::Expired,
                        _ => end.unwrap_or(D::Done),
                    });
                }
            }
        }
        if let Some(p) = &parts {
            results.retain(|i, _| (*i as usize) < p.len());
        }
        if end == Some(D::Expired) && results.values().any(|v| matches!(v, PartResult::Accepted { .. })) {
            end = Some(D::Cancelled);
        }
        let next = parts.as_ref().and_then(|p| (0..p.len() as u32).find(|i| !results.contains_key(i)));
        let bot = &self.customers[&r.customer].bot;
        let doubt = r.begun_twice() || next.is_some_and(|p| r.doubt(&self.bots[bot].pk, p))
            || results.values().any(|v| matches!(v, PartResult::Uncertain { .. }));
        let state = if parts.is_some() && next.is_none() && !doubt {
            D::Done
        } else if let Some(end) = end {
            end
        } else if doubt {
            D::Uncertain
        } else if parts.is_some() {
            D::Begun
        } else if r.expired || r.until.is_some_and(|t| at >= t) {
            D::Expired
        } else {
            D::Waiting
        };
        ActionView {
            action: r.id.clone(), customer: r.customer.clone(), bot: bot.clone(),
            gen: r.gen, state, until: r.until, stop: None, next, parts, results, contradicted, machine: Some(Some(self.bots[bot].pk.clone())), text: None, answers: r.answers.clone(),
            files: r.files.iter().map(|(name, mime, bytes)| crate::bridge::File {
                name: Private::new(name.as_str()), mime: Private::new(mime.as_str()), size: bytes.len() as u64,
                sha256: crate::store::hex(&<sha2::Sha256 as sha2::Digest>::digest(bytes)),
            }).collect(),
            begun: r.reports.iter().find(|x| matches!(x.step, Step::Begun { .. }))
                .map(|x| BegunBy { machine: x.pk.clone(), at: x.at }),
        }
    }

    /// Why a `begun` from `at` never was one; a stop of now is none.
    fn begun_refused(&self, r: &Reply, at: u64) -> Option<Stop> {
        let ended = matches!(self.delivery(r, 0).state, D::Done | D::Cancelled | D::Expired | D::CustomerLeft);
        if ended || r.until.is_some_and(|t| at >= t) {
            return Some(Stop::Ended);
        }
        self.earlier_open(r).then_some(Stop::Earlier)
    }

    fn earlier_open(&self, r: &Reply) -> bool {
        let earlier = self.replies.iter().filter(|x| x.customer == r.customer && x.until.is_some())
            .take_while(|x| x.id != r.id);
        let displaced = self.replies.iter().filter(|x| x.customer == r.customer && x.until.is_none() && x.begun() && x.id != r.id);
        earlier.chain(displaced).any(|x| !self.closed(&self.delivery(x, self.now)))
    }

    fn closed(&self, v: &ActionView) -> bool {
        let c = &self.customers[&v.customer];
        matches!(v.state, D::Done | D::Cancelled | D::Expired | D::CustomerLeft)
            || (v.parts.is_none() && (c.gen != v.gen || c.state != C::Active))
    }

    fn stop(&self, r: &Reply, v: &ActionView) -> Option<Stop> {
        let c = &self.customers[&r.customer];
        if self.closed(v) {
            return Some(Stop::Ended);
        }
        if r.until.is_none() {
            return Some(Stop::Displaced);
        }
        if c.state != C::Active || c.gen != r.gen {
            return Some(Stop::GenerationOver);
        }
        if r.begun_twice() { return Some(Stop::Contradicts); }
        if v.state == D::Uncertain {
            return Some(Stop::Uncertain);
        }
        if let Some((have, need)) = self.seats.filter(|(have, need)| have < need && v.parts.is_some()) {
            return Some(Stop::Seats { have, need });
        }
        if self.resting || self.bots[&c.bot].paused {
            return Some(Stop::Paused);
        }
        if let Some(until) = c.hold.filter(|t| *t > self.now) {
            return Some(Stop::Held { until });
        }
        if r.out > self.gate {
            return Some(Stop::Waits);
        }
        self.earlier_open(r).then_some(Stop::Earlier)
    }
}
