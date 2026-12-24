use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use redb::ReadableTable;

use super::db::{definition, DB_FILE};
use super::seal::{Sealer, Table};
use super::*;

const CHAT: i64 = 7_314_159_265;
const TOKEN: &str = "110201543:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
const TEXT: &str = "Where is my parcel?";

struct Place {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    key: PathBuf,
}

impl Place {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (data, key) = (tmp.path().join("data"), tmp.path().join("bridge.key"));
        create_key_file(&key).expect("key file");
        Self { _tmp: tmp, data, key }
    }
    fn create(&self) -> Store {
        let s = Store::create(&self.data, &self.key).expect("create");
        s.set_bot(&Bot { id: 42, token: Private::new(TOKEN) }).expect("bot");
        s
    }
    fn open(&self) -> Store {
        Store::open(&self.data, &self.key).expect("open")
    }
    fn raw(&self) -> Vec<u8> {
        fs::read(self.data.join(DB_FILE)).expect("raw file")
    }
}

fn msg(message_id: i64, text: &str) -> NewMessage {
    NewMessage {
        chat_id: TelegramId(CHAT),
        message_id,
        date: 1_790_000_000,
        edit_date: None,
        reply_to: None,
        text: Some(Private::new(text)),
        omitted: None,
    }
}

fn profile(first: &str) -> Profile {
    Profile {
        first_name: Private::new(first),
        last_name: Some(Private::new("Quillfeather")),
        username: Some(Private::new("aurelia_q")),
    }
}

/// One message brought to `Open` as request `r1`.
fn open_request(s: &Store) -> IdempotencyKey {
    s.commit_batch(11, &[msg(1, TEXT)]).expect("batch");
    let key = s.inbox().expect("inbox")[0].key.clone();
    s.store_body(&key, &Private::new("{\"text\":\"parcel\"}"), 1).expect("body");
    s.store_request_id(&key, "r1").expect("request id");
    key
}

fn answer(id: &str, parts: &[&str]) -> NewAnswer {
    NewAnswer {
        id: id.into(),
        request_id: "r1".into(),
        closes_request: true,
        parts: parts.iter().map(|p| Private::new(*p)).collect(),
    }
}

fn marks(s: &Store, id: &str) -> Vec<PartMark> {
    s.answer(id).expect("read").expect("answer").parts.iter().map(|p| p.mark).collect()
}

const SENT: PartMark = PartMark::Sent { message_id: Some(900) };

fn raw_get(s: &Store, t: Table) -> Vec<(Vec<u8>, Vec<u8>)> {
    let tx = s.db.begin_write().expect("tx");
    let table = tx.open_table(definition(t)).expect("table");
    let rows = table
        .iter()
        .expect("iter")
        .map(|r| r.map(|(k, v)| (k.value().to_vec(), v.value().to_vec())).expect("row"))
        .collect();
    rows
}

fn raw_put(s: &Store, t: Table, k: &[u8], v: &[u8]) {
    let tx = s.db.begin_write().expect("tx");
    tx.open_table(definition(t)).expect("table").insert(k, v).expect("insert");
    tx.commit().expect("commit");
}

// --- sealing ---

#[test]
fn a_changed_byte_does_not_open() {
    let s = Sealer::new(&[1; 32]);
    let k = s.record_key(Table::Inbox, b"a");
    let blob = s.seal(Table::Inbox, &k, b"hello").expect("seal");
    assert_eq!(&**s.open(Table::Inbox, &k, &blob).expect("open"), b"hello");
    for i in 0..blob.len() {
        let mut bad = blob.clone();
        bad[i] ^= 1;
        assert!(matches!(s.open(Table::Inbox, &k, &bad), Err(Error::Unseal(_))), "byte {i}");
    }
    for n in 0..blob.len() {
        assert!(matches!(s.open(Table::Inbox, &k, &blob[..n]), Err(Error::Unseal(_))), "cut {n}");
    }
}

#[test]
fn a_value_opens_only_under_its_key_record_and_table() {
    let s = Sealer::new(&[1; 32]);
    let (a, b) = (s.record_key(Table::Inbox, b"a"), s.record_key(Table::Inbox, b"b"));
    let blob = s.seal(Table::Inbox, &a, b"hello").expect("seal");
    assert!(s.open(Table::Inbox, &b, &blob).is_err(), "other record");
    assert!(s.open(Table::Outbox, &a, &blob).is_err(), "other table");
    assert!(Sealer::new(&[2; 32]).open(Table::Inbox, &a, &blob).is_err(), "other key");
}

#[test]
fn nonces_and_record_keys_differ() {
    let s = Sealer::new(&[1; 32]);
    let k = s.record_key(Table::Inbox, b"a");
    let one = s.seal(Table::Inbox, &k, b"x").expect("seal");
    let two = s.seal(Table::Inbox, &k, b"x").expect("seal");
    assert_ne!(one, two);
    assert_ne!(k, s.record_key(Table::Outbox, b"a"));
    assert_ne!(k, Sealer::new(&[2; 32]).record_key(Table::Inbox, b"a"));
}

#[test]
fn idempotency_key_is_pinned_and_separates_every_field() {
    let s = Sealer::new(&[1; 32]);
    let k = |bot, chat, m, e, t| s.idempotency_key(bot, TelegramId(chat), m, e, t).as_str().to_owned();
    let base = k(42, 5, 6, None, Some("hi"));
    // computed with Python's hmac and hashlib
    assert_eq!(base, "tg1:08a055617fe96975c5345048b8ae08e37794e89394a4b8051f50f10bc76275fa");
    for other in [
        k(43, 5, 6, None, Some("hi")),
        k(42, 6, 5, None, Some("hi")),
        k(42, 5, 7, None, Some("hi")),
        k(42, 5, 6, Some(9), Some("hi")),
        k(42, 5, 6, None, Some("ho")),
        k(42, 5, 6, None, Some("")),
        k(42, 5, 6, None, None),
    ] {
        assert_ne!(base, other);
    }
    assert_ne!(k(42, 5, 6, None, Some("")), k(42, 5, 6, None, None));
}

#[test]
fn swapped_moved_and_foreign_records_fail_in_the_store() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(3, &[msg(1, "one"), msg(2, "two")]).expect("batch");
    let rows = raw_get(&s, Table::Inbox);
    raw_put(&s, Table::Inbox, &rows[0].0, &rows[1].1);
    assert!(matches!(s.inbox(), Err(Error::Unseal("inbox"))), "swapped");
    raw_put(&s, Table::Inbox, &rows[0].0, &rows[0].1);
    assert_eq!(s.inbox().expect("restored").len(), 2);
    raw_put(&s, Table::Outbox, &rows[0].0, &rows[0].1);
    assert!(matches!(s.outbox(), Err(Error::Unseal("outbox"))), "moved to another table");
}

// --- key file, lock, schema ---

#[test]
fn a_wrong_key_is_refused_at_open() {
    let p = Place::new();
    drop(p.create());
    fs::write(&p.key, [9u8; 32]).expect("other key");
    assert!(matches!(Store::open(&p.data, &p.key), Err(Error::Unseal("meta"))));
}

#[test]
fn key_file_is_random_private_and_never_overwritten() {
    let p = Place::new();
    let first = fs::read(&p.key).expect("key");
    assert_eq!(first.len(), 32);
    assert_eq!(fs::metadata(&p.key).expect("meta").permissions().mode() & 0o777, 0o600);
    assert!(create_key_file(&p.key).is_err());
    assert_eq!(fs::read(&p.key).expect("key"), first);
    assert_ne!(fs::read(Place::new().key).expect("key"), first);
}

#[test]
fn key_file_with_wider_permissions_or_wrong_length_is_refused() {
    let p = Place::new();
    drop(p.create());
    let refused = || matches!(Store::open(&p.data, &p.key), Err(Error::KeyFile(_)));
    for mode in [0o640, 0o604, 0o620, 0o601, 0o700] {
        fs::set_permissions(&p.key, fs::Permissions::from_mode(mode)).expect("chmod");
        assert!(refused(), "mode {mode:o}");
    }
    fs::set_permissions(&p.key, fs::Permissions::from_mode(0o600)).expect("chmod");
    let key = fs::read(&p.key).expect("key");
    fs::write(&p.key, &key[..31]).expect("short");
    assert!(refused(), "31 bytes");
    fs::write(&p.key, [key.as_slice(), b"\n"].concat()).expect("long");
    assert!(refused(), "33 bytes");
    fs::write(&p.key, &key).expect("restore");
    fs::set_permissions(&p.key, fs::Permissions::from_mode(0o400)).expect("chmod");
    p.open();
}

#[test]
fn key_file_inside_the_data_directory_is_refused() {
    let p = Place::new();
    fs::create_dir_all(p.data.join("sub")).expect("dir");
    let inside = p.data.join("sub/bridge.key");
    create_key_file(&inside).expect("key");
    let refused = |data: &Path, key: &Path| matches!(Store::create(data, key), Err(Error::KeyFile(_)));
    assert!(refused(&p.data, &inside), "plain");
    let link = p.key.with_extension("link");
    symlink(&inside, &link).expect("symlink");
    assert!(refused(&p.data, &link), "key behind a symlink");
    let alias = p.key.with_extension("alias");
    symlink(&p.data, &alias).expect("symlink");
    assert!(refused(&alias, &inside), "data directory behind a symlink");
    assert!(!p.data.join(DB_FILE).exists());
}

#[test]
fn open_never_creates_and_create_never_replaces() {
    let p = Place::new();
    assert!(matches!(Store::open(&p.data, &p.key), Err(Error::Missing)));
    let s = p.create();
    s.commit_batch(5, &[]).expect("batch");
    drop(s);
    assert!(matches!(Store::create(&p.data, &p.key), Err(Error::Exists)));
    assert_eq!(p.open().offset().expect("offset"), Some(5));
    assert_eq!(fs::metadata(&p.data).expect("meta").permissions().mode() & 0o777, 0o700);
    let mode = fs::metadata(p.data.join(DB_FILE)).expect("meta").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn an_interrupted_create_can_be_repeated() {
    let p = Place::new();
    fs::create_dir_all(&p.data).expect("dir");
    fs::write(p.data.join(format!("{DB_FILE}.new")), b"half").expect("leftover");
    p.create();
}

#[test]
fn another_schema_version_is_refused() {
    let p = Place::new();
    let s = p.create();
    let (k, mut v) = raw_get(&s, Table::Meta)
        .into_iter()
        .find(|(k, _)| k == b"schema")
        .expect("schema record under its plain key");
    v[..4].copy_from_slice(&2u32.to_le_bytes());
    raw_put(&s, Table::Meta, &k, &v);
    drop(s);
    assert!(matches!(Store::open(&p.data, &p.key), Err(Error::Schema { found: 2, known: 1 })));
}

#[test]
#[ignore = "child process of the tests below"]
fn child() {
    let var = |n: &str| std::env::var(n).expect("env");
    let (data, key) = (PathBuf::from(var("MB_DATA")), PathBuf::from(var("MB_KEY")));
    match var("MB_STEP").as_str() {
        "open" => match Store::open(&data, &key) {
            Err(Error::Locked) => std::process::exit(7),
            Err(_) => std::process::exit(8),
            Ok(_) => std::process::exit(0),
        },
        step => {
            let s = Store::open(&data, &key).expect("open");
            steps()[step.parse::<usize>().expect("index")].1(&s);
            // no destructor runs: redb and the lock are left as a crash leaves them
            std::process::abort();
        }
    }
}

fn run_child(p: &Place, step: &str) -> std::process::ExitStatus {
    Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", "store::tests::child", "--ignored"])
        .env("MB_DATA", &p.data)
        .env("MB_KEY", &p.key)
        .env("MB_STEP", step)
        .output()
        .expect("child")
        .status
}

#[test]
fn a_second_process_is_refused() {
    let p = Place::new();
    let s = p.create();
    assert_eq!(run_child(&p, "open").code(), Some(7));
    assert!(matches!(Store::open(&p.data, &p.key), Err(Error::Locked)), "same process");
    drop(s);
    assert_eq!(run_child(&p, "open").code(), Some(0));
}

// --- what the file and Debug show ---

#[test]
fn nothing_readable_in_the_raw_file() {
    let p = Place::new();
    let s = p.create();
    let customer = Customer { user_id: TelegramId(CHAT), profile: profile("Aurelia"), state: CustomerState::Active };
    s.add_customer(&customer).expect("customer");
    s.add_door_key(&Private::new("mrk_doorsecret")).expect("door key");
    open_request(&s);
    s.store_answer(&answer("ans-visible", &["It arrives tomorrow"])).expect("answer");
    drop(s);
    let raw = p.raw();
    let id = CHAT.to_string();
    let (le, be) = (CHAT.to_le_bytes(), CHAT.to_be_bytes());
    for needle in [
        id.as_bytes(), &le, &be, TEXT.as_bytes(), b"parcel", b"Aurelia", b"Quillfeather",
        b"aurelia_q", b"It arrives", b"ans-visible", b"mrk_", TOKEN.as_bytes(), b"tg1:", b"message_id",
    ] {
        let hit = raw.windows(needle.len()).any(|w| w == needle);
        assert!(!hit, "readable: {}", String::from_utf8_lossy(needle));
    }
}

#[test]
fn debug_shows_no_secret_and_no_customer_data() {
    let p = Place::new();
    let s = p.create();
    let customer = Customer { user_id: TelegramId(CHAT), profile: profile("Aurelia"), state: CustomerState::Active };
    s.add_customer(&customer).expect("customer");
    s.add_door_key(&Private::new("mrk_doorsecret")).expect("door key");
    let key = open_request(&s);
    s.store_answer(&answer("a1", &["It arrives tomorrow"])).expect("answer");
    let shown = format!(
        "{:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
        s, s.bot(), s.door_key(1), s.customers(), s.message(&key), s.request("r1"), s.answer("a1"), msg(1, TEXT),
    );
    for needle in [&CHAT.to_string(), TOKEN, "mrk_", "parcel", "Aurelia", "Quillfeather", "aurelia_q", "arrives"] {
        assert!(!shown.contains(needle), "{needle} in {shown}");
    }
}

// --- transactions ---

#[test]
fn a_refetched_batch_adds_nothing() {
    let p = Place::new();
    let s = p.create();
    let batch = [msg(1, "one"), msg(2, "two"), msg(2, "two")];
    assert_eq!(s.commit_batch(3, &batch).expect("batch"), 2);
    let before = s.inbox().expect("inbox");
    s.store_body(&before[0].key, &Private::new("{}"), 1).expect("body");
    let before = s.inbox().expect("inbox");
    assert_eq!(s.commit_batch(3, &batch).expect("refetch"), 0);
    assert_eq!(s.inbox().expect("inbox"), before);
    let edit = NewMessage { edit_date: Some(77), ..msg(1, "one, corrected") };
    assert_eq!(s.commit_batch(4, &[edit]).expect("edit"), 1);
}

#[test]
fn a_message_keeps_all_that_its_body_needs() {
    let p = Place::new();
    let s = p.create();
    let m = NewMessage {
        edit_date: Some(1_790_000_060),
        reply_to: Some(4),
        omitted: Some("photo".into()),
        ..msg(5, "caption")
    };
    s.commit_batch(2, std::slice::from_ref(&m)).expect("batch");
    drop(s);
    let r = p.open().inbox().expect("inbox").remove(0);
    let stored = NewMessage {
        chat_id: r.chat_id,
        message_id: r.message_id,
        date: r.date,
        edit_date: r.edit_date,
        reply_to: r.reply_to,
        text: r.text,
        omitted: r.omitted,
    };
    assert_eq!(stored, m);
}

#[test]
fn a_lower_offset_is_stored() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(900, &[]).expect("batch");
    s.commit_batch(12, &[]).expect("batch");
    assert_eq!(s.offset().expect("offset"), Some(12));
}

#[test]
fn batch_and_offset_commit_together_or_not_at_all() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(2, &[msg(2, "two")]).expect("batch");
    let (k, v) = raw_get(&s, Table::Inbox).remove(0);
    raw_put(&s, Table::Inbox, &k, b"broken");
    // message 1 is written before message 2 fails
    assert!(s.commit_batch(9, &[msg(1, "one"), msg(2, "two"), msg(3, "three")]).is_err());
    raw_put(&s, Table::Inbox, &k, &v);
    assert_eq!(s.offset().expect("offset"), Some(2));
    assert_eq!(s.inbox().expect("inbox").len(), 1);
}

#[test]
fn a_batch_needs_a_bot_and_the_bot_never_changes() {
    let p = Place::new();
    let s = Store::create(&p.data, &p.key).expect("create");
    assert!(matches!(s.commit_batch(1, &[msg(1, "x")]), Err(Error::Unknown("bot"))));
    s.set_bot(&Bot { id: 42, token: Private::new("a") }).expect("bot");
    s.set_bot(&Bot { id: 42, token: Private::new("b") }).expect("new token");
    assert_eq!(s.bot().expect("read").expect("bot").token.expose(), "b");
    assert!(matches!(s.set_bot(&Bot { id: 43, token: Private::new("c") }), Err(Error::OtherBot)));
}

#[test]
fn a_profile_update_leaves_the_state_alone() {
    let p = Place::new();
    let s = p.create();
    let user_id = TelegramId(CHAT);
    let c = Customer { user_id, profile: profile("Aurelia"), state: CustomerState::Active };
    assert!(matches!(s.update_profile(user_id, &profile("X")), Err(Error::Unknown("customer"))));
    assert!(s.add_customer(&c).expect("add"));
    s.set_customer_state(user_id, CustomerState::Blocked).expect("block");
    assert!(!s.add_customer(&c).expect("add again"), "an existing customer is not replaced");
    let renamed = Profile { first_name: Private::new("Aurelie"), last_name: None, username: None };
    s.update_profile(user_id, &renamed).expect("update");
    let want = Customer { user_id, profile: renamed, state: CustomerState::Blocked };
    assert_eq!(s.customer(user_id).expect("read"), Some(want.clone()));
    s.set_customer_state(user_id, CustomerState::Active).expect("unblock");
    assert_eq!(s.customers().expect("read"), vec![Customer { state: CustomerState::Active, ..want }]);
}

#[test]
fn door_keys_keep_current_and_previous() {
    let p = Place::new();
    let s = p.create();
    assert_eq!(s.current_door_key().expect("read"), None);
    for (n, secret) in ["k1", "k2", "k3"].iter().enumerate() {
        assert_eq!(s.add_door_key(&Private::new(*secret)).expect("add"), n as u32 + 1);
    }
    assert_eq!(s.current_door_key().expect("read").expect("key").secret.expose(), "k3");
    assert_eq!(s.door_key(2).expect("read").expect("key").secret.expose(), "k2");
    assert_eq!(s.door_key(1).expect("read"), None);
}

#[test]
fn a_body_is_stored_once_and_a_request_id_never_changes() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(2, &[msg(1, TEXT), msg(2, "b")]).expect("batch");
    let rows = s.inbox().expect("inbox");
    let (a, b) = (&rows[0].key, &rows[1].key);
    assert!(matches!(s.store_request_id(a, "r1"), Err(Error::Illegal(_))), "before a body");
    let body = Private::new("{ \"text\" : \"\\u00e4 ä\" }");
    s.store_body(a, &body, 3).expect("body");
    assert!(matches!(s.store_body(a, &Private::new("{}"), 4), Err(Error::Illegal(_))));
    let m = s.message(a).expect("read").expect("message");
    assert_eq!(m.body, Some(StoredBody { json: body, key_generation: 3 }));
    s.store_request_id(a, "r1").expect("id");
    s.store_request_id(a, "r1").expect("the same reply again");
    assert!(matches!(s.store_request_id(a, "r2"), Err(Error::Illegal(_))));
    s.store_body(b, &Private::new("{}"), 3).expect("body");
    assert!(matches!(s.store_request_id(b, "r1"), Err(Error::Illegal(_))), "id of another message");
    assert_eq!(s.request("r1").expect("read").expect("request").key, *a);
    assert_eq!(s.message(b).expect("read").expect("message").state, InboxState::Submitting);
}

#[test]
fn an_answer_is_stored_once_and_closes_its_request() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    let state = || s.message(&key).expect("read").expect("message").state;
    assert!(matches!(s.store_answer(&NewAnswer { request_id: "r9".into(), ..answer("a", &["x"]) }), Err(Error::Unknown("request"))));
    assert!(matches!(s.store_answer(&answer("a", &[])), Err(Error::Illegal(_))));
    assert!(s.store_answer(&NewAnswer { closes_request: false, ..answer("m1", &["wait"]) }).expect("message"));
    assert_eq!(state(), InboxState::Open);
    assert!(s.store_answer(&answer("a1", &["x", "y"])).expect("answer"));
    assert_eq!(state(), InboxState::Closed);
    s.mark_part("a1", 0, PartMark::Sending).expect("sending");
    assert!(!s.store_answer(&answer("a1", &["other"])).expect("listed again"));
    assert_eq!(marks(&s, "a1"), [PartMark::Sending, PartMark::Pending]);
    assert_eq!(s.request("r1").expect("read").expect("request").answers, ["m1", "a1"]);
    let order: Vec<_> = s.outbox().expect("outbox").into_iter().map(|o| o.id).collect();
    assert_eq!(order, ["m1", "a1"]);
}

#[test]
fn only_legal_part_transitions() {
    use PartMark::*;
    let all = [Pending, Sending, SENT, Uncertain, Failed];
    let legal = [
        (Pending, Sending), (Pending, Failed),
        (Sending, Pending), (Sending, SENT), (Sending, Uncertain), (Sending, Failed),
        (Uncertain, SENT), (Uncertain, Failed),
    ];
    for from in all {
        for to in all {
            assert_eq!(from.may_become(to), legal.contains(&(from, to)), "{from:?} -> {to:?}");
        }
    }
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    assert!(matches!(s.mark_part("a1", 0, SENT), Err(Error::Illegal(_))));
    assert_eq!(marks(&s, "a1"), [Pending]);
    assert!(matches!(s.mark_part("a1", 1, Sending), Err(Error::Unknown("part"))));
    assert!(matches!(s.mark_part("a2", 0, Sending), Err(Error::Unknown("answer"))));
}

#[test]
fn a_part_waits_for_every_earlier_part() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x", "y"])).expect("answer");
    let second = || s.mark_part("a1", 1, PartMark::Sending);
    assert!(matches!(second(), Err(Error::Illegal(_))), "first pending");
    s.mark_part("a1", 0, PartMark::Sending).expect("sending");
    assert!(matches!(second(), Err(Error::Illegal(_))), "first sending");
    s.mark_part("a1", 0, PartMark::Uncertain).expect("uncertain");
    assert!(matches!(second(), Err(Error::Illegal(_))), "first uncertain");
    s.mark_part("a1", 0, PartMark::Sent { message_id: None }).expect("resolved");
    second().expect("first sent");
}

#[test]
fn text_goes_only_when_closed_and_settled() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    let refused = || matches!(s.delete_text(&key), Err(Error::Illegal(_)));
    assert!(refused(), "open");
    s.store_answer(&answer("a1", &["x", "y"])).expect("answer");
    assert!(refused(), "pending");
    s.mark_part("a1", 0, PartMark::Sending).expect("sending");
    s.mark_part("a1", 0, PartMark::Uncertain).expect("uncertain");
    assert!(refused(), "uncertain");
    s.mark_part("a1", 0, PartMark::Failed).expect("resolved");
    s.mark_part("a1", 1, PartMark::Failed).expect("given up");
    s.delete_text(&key).expect("delete");
    s.delete_text(&key).expect("again");
    let m = s.message(&key).expect("read").expect("record stays");
    assert_eq!((m.text, m.body, m.state), (None, None, InboxState::Closed));
    let a = s.answer("a1").expect("read").expect("answer stays");
    assert!(a.parts.iter().all(|p| p.text.is_none()));
    assert_eq!(s.commit_batch(11, &[msg(1, TEXT)]).expect("refetch"), 0, "still known");
}

#[test]
fn a_request_without_answer_is_closed_once() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    s.close_request(&key).expect("discarded at the door");
    assert!(matches!(s.close_request(&key), Err(Error::Illegal(_))));
    assert!(matches!(s.store_body(&key, &Private::new("{}"), 1), Err(Error::Illegal(_))));
    s.delete_text(&key).expect("nothing to settle");
    assert!(s.store_answer(&answer("late", &["x"])).expect("late answer"));
}

// --- restart ---

type Step = (&'static str, fn(&Store), fn(&Store));

fn first_key(s: &Store) -> IdempotencyKey {
    s.inbox().expect("inbox")[0].key.clone()
}

/// Each commit of a request's life, and what a restart must find after it.
fn steps() -> Vec<Step> {
    fn state(s: &Store) -> InboxState {
        s.inbox().expect("inbox")[0].state
    }
    vec![
        (
            "batch",
            |s| assert_eq!(s.commit_batch(11, &[msg(1, TEXT)]).expect("batch"), 1),
            |s| {
                assert_eq!(s.offset().expect("offset"), Some(11));
                assert_eq!(s.inbox().expect("inbox")[0].text, Some(Private::new(TEXT)));
                assert_eq!(state(s), InboxState::New);
            },
        ),
        (
            "body",
            |s| s.store_body(&first_key(s), &Private::new("{\"a\": 1}"), 1).expect("body"),
            |s| {
                let body = s.inbox().expect("inbox")[0].body.clone().expect("body");
                assert_eq!((body.json.expose(), body.key_generation), ("{\"a\": 1}", 1));
                assert_eq!(state(s), InboxState::Submitting);
            },
        ),
        (
            "request id",
            |s| s.store_request_id(&first_key(s), "r1").expect("id"),
            |s| {
                assert_eq!(s.request("r1").expect("read").expect("request").chat_id, TelegramId(CHAT));
                assert_eq!(state(s), InboxState::Open);
            },
        ),
        (
            "answer",
            |s| assert!(s.store_answer(&answer("a1", &["x", "y"])).expect("answer")),
            |s| assert_eq!(marks(s, "a1"), [PartMark::Pending, PartMark::Pending]),
        ),
        (
            "sending, sent",
            |s| {
                s.mark_part("a1", 0, PartMark::Sending).expect("sending");
                s.mark_part("a1", 0, SENT).expect("sent");
            },
            |s| assert_eq!(marks(s, "a1"), [SENT, PartMark::Pending]),
        ),
        (
            "sending",
            |s| s.mark_part("a1", 1, PartMark::Sending).expect("sending"),
            |s| assert_eq!(marks(s, "a1"), [SENT, PartMark::Uncertain]),
        ),
        (
            "resolved",
            |s| s.mark_part("a1", 1, PartMark::Failed).expect("failed"),
            |s| assert!(s.answer("a1").expect("read").expect("answer").is_settled()),
        ),
        (
            "text deleted",
            |s| s.delete_text(&first_key(s)).expect("delete"),
            |s| assert_eq!(s.inbox().expect("inbox")[0].text, None),
        ),
    ]
}

#[test]
fn every_commit_survives_a_clean_reopen() {
    let p = Place::new();
    drop(p.create());
    for (name, act, check) in steps() {
        println!("{name}");
        act(&p.open());
        check(&p.open());
        check(&p.open());
    }
}

#[test]
fn every_commit_survives_an_aborted_process() {
    let p = Place::new();
    drop(p.create());
    for (i, (name, _, check)) in steps().into_iter().enumerate() {
        let status = run_child(&p, &i.to_string());
        assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(6), "{name}");
        check(&p.open());
    }
}
