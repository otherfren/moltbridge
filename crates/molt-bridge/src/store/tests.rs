use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::Command;

use redb::ReadableTable;

use super::db::{begin_write, check_data_dir, create_dirs, definition, DB_FILE, SEEN_MAX};
use super::records::{CustomerRecord, Seen, Version};
use super::seal::{load_key_file, Sealer, Table};
use super::*;

const CHAT: i64 = 7_314_159_265;
const TOKEN: &str = "110201543:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
const KEY: &str = "mrk_0123456789abcdef_first";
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
    /// A store with the bot, one door key and the active customer `CHAT`.
    fn create(&self) -> Store {
        let s = self.bare();
        assert!(s.add_customer(&customer(CHAT)).expect("customer"));
        s
    }
    /// A store nobody wrote to yet.
    fn bare(&self) -> Store {
        let s = Store::create(&self.data, &self.key).expect("create");
        s.set_bot(&Bot { id: 42, token: Private::new(TOKEN) }).expect("bot");
        assert_eq!(s.add_door_key(&Private::new(KEY)).expect("door key"), 1);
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
        update_id: message_id,
        chat_id: TelegramId(CHAT),
        message_id,
        date: 1_790_000_000,
        edit_date: None,
        reply_to: None,
        text: Some(Private::new(text)),
        omitted: None,
    }
}

fn customer(id: i64) -> Customer {
    Customer { user_id: TelegramId(id), profile: profile("Aurelia"), state: CustomerState::Active }
}

fn added(n: usize) -> BatchResult {
    BatchResult { added: n, refused: 0 }
}

fn make_dir(p: &Path) {
    fs::create_dir(p).expect("dir");
    fs::set_permissions(p, fs::Permissions::from_mode(0o700)).expect("chmod");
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
    s.store_request_id(&key, "r1", 7).expect("request id");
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
    let tx = begin_write(&s.db).expect("tx");
    let table = tx.open_table(definition(t)).expect("table");
    let rows = table
        .iter()
        .expect("iter")
        .map(|r| r.map(|(k, v)| (k.value().to_vec(), v.value().to_vec())).expect("row"))
        .collect();
    rows
}

fn raw_put(s: &Store, t: Table, k: &[u8], v: &[u8]) {
    let tx = begin_write(&s.db).expect("tx");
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
    let k = |bot, m: &NewMessage| s.idempotency_key(bot, m).as_str().to_owned();
    let base = NewMessage { update_id: 8, chat_id: TelegramId(5), ..msg(6, "hi") };
    let edited = NewMessage { edit_date: Some(9), ..base.clone() };
    // computed with Python's hmac and hashlib
    assert_eq!(k(42, &base), "tg1:d3522591a3b17717f6adaf62168029be4b968bbeb467d68c4ddded1f4509126f");
    assert_eq!(k(42, &edited), "tg1:b24c34783081f3276adde4f7407fa3bbdf15d0e70a2668258957b69321b8d7a9");
    let text = |t: Option<&str>| NewMessage { text: t.map(Private::new), ..base.clone() };
    let keys = [
        k(42, &base),
        k(43, &base),
        k(42, &NewMessage { chat_id: TelegramId(6), ..base.clone() }),
        k(42, &NewMessage { message_id: 7, ..base.clone() }),
        k(42, &edited),
        k(42, &NewMessage { edit_date: Some(10), ..edited.clone() }),
        k(42, &NewMessage { update_id: 9, ..edited.clone() }),
        k(42, &text(Some("ho"))),
        k(42, &text(Some(""))),
        k(42, &text(None)),
    ];
    let distinct: std::collections::HashSet<_> = keys.iter().collect();
    assert_eq!(distinct.len(), keys.len());
    assert_eq!(k(42, &NewMessage { update_id: 9, ..base.clone() }), keys[0], "only edits carry it");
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
    let other = Place::new().create();
    other.commit_batch(3, &[msg(1, "one")]).expect("batch");
    let foreign = raw_get(&other, Table::Inbox).remove(0);
    raw_put(&s, Table::Inbox, &rows[0].0, &foreign.1);
    assert!(matches!(s.inbox(), Err(Error::Unseal("inbox"))), "foreign value under an own key");
    raw_put(&s, Table::Inbox, &rows[0].0, &rows[0].1);
    raw_put(&s, Table::Inbox, &foreign.0, &foreign.1);
    assert!(matches!(s.inbox(), Err(Error::Unseal("inbox"))), "whole foreign row");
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
fn a_crash_while_the_key_file_is_made_leaves_none() {
    let p = Place::new();
    fs::remove_file(&p.key).expect("remove");
    let signal = std::os::unix::process::ExitStatusExt::signal(&run_child(&p, "short key"));
    assert_eq!(signal, Some(rustix::process::Signal::XFSZ.as_raw()));
    assert!(!p.key.exists(), "{:?}", fs::read(&p.key).map(|k| k.len()));
    create_key_file(&p.key).expect("again");
    p.create();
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
    make_dir(&p.data);
    make_dir(&p.data.join("sub"));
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
fn a_key_file_with_a_second_link_or_another_owner_is_refused() {
    let p = Place::new();
    drop(p.create());
    let copy = p.data.join("copy");
    fs::hard_link(&p.key, &copy).expect("link");
    assert!(matches!(Store::open(&p.data, &p.key), Err(Error::KeyFile("more than one hard link"))));
    fs::remove_file(&copy).expect("unlink");
    let me = fs::metadata(&p.key).expect("meta").uid();
    load_key_file(&p.key, &p.data, me).expect("own file");
    let other = load_key_file(&p.key, &p.data, me + 1);
    assert!(matches!(other, Err(Error::KeyFile("owned by another user"))));
}

#[test]
fn a_data_directory_open_to_others_is_refused() {
    let p = Place::new();
    make_dir(&p.data);
    let chmod = |m| fs::set_permissions(&p.data, fs::Permissions::from_mode(m)).expect("chmod");
    for mode in [0o750, 0o710, 0o720, 0o701, 0o704, 0o1777] {
        chmod(mode);
        let created = Store::create(&p.data, &p.key);
        assert!(matches!(created, Err(Error::DataDir(_))), "create in {mode:o}");
    }
    assert_eq!(fs::read_dir(&p.data).expect("dir").count(), 0, "nothing written");
    chmod(0o700);
    drop(p.create());
    chmod(0o770);
    assert!(matches!(Store::open(&p.data, &p.key), Err(Error::DataDir(_))));
    chmod(0o700);
    let me = fs::metadata(&p.data).expect("meta").uid();
    check_data_dir(&p.data, me).expect("own directory");
    assert!(matches!(check_data_dir(&p.data, me + 1), Err(Error::DataDir("owned by another user"))));
}

#[test]
fn the_parent_of_every_created_directory_is_synced() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let mut synced = Vec::new();
    let mut run = |dir: &Path| {
        synced.clear();
        create_dirs(dir, |d| {
            synced.push(d.to_path_buf());
            Ok(())
        })
        .expect("create");
        synced.clone()
    };
    let deep = root.join("a/b/c");
    assert_eq!(run(&deep), [root.to_path_buf(), root.join("a"), root.join("a/b")]);
    assert_eq!(run(&deep), Vec::<PathBuf>::new());
    for d in ["a", "a/b", "a/b/c"] {
        assert_eq!(fs::metadata(root.join(d)).expect("meta").mode() & 0o777, 0o700, "{d}");
    }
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
fn a_create_leaves_alone_what_others_put_there() {
    let p = Place::new();
    make_dir(&p.data);
    let theirs = p.data.join(format!("{DB_FILE}.new"));
    create_key_file(&theirs).expect("key of another bridge");
    let key = fs::read(&theirs).expect("key");
    let db = p.data.join(DB_FILE);
    // a link to nowhere: not seen before, there when the store gets its name
    symlink(p.data.join("nowhere"), &db).expect("link");
    assert!(matches!(Store::create(&p.data, &p.key), Err(Error::Exists)));
    assert!(fs::symlink_metadata(&db).expect("kept").is_symlink());
    fs::remove_file(&db).expect("remove");
    p.create();
    assert_eq!(fs::read(&theirs).expect("kept"), key);
    assert_eq!(fs::read_dir(&p.data).expect("dir").count(), 3, "store, lock and theirs");
}

#[test]
fn a_lock_file_is_empty_and_no_link() {
    let p = Place::new();
    drop(p.create());
    let lock = p.data.join("lock");
    fs::write(&lock, "theirs").expect("write");
    assert!(Store::open(&p.data, &p.key).expect_err("refused").is_lasting());
    assert_eq!(fs::read(&lock).expect("kept"), b"theirs");
    fs::remove_file(&lock).expect("remove");
    let elsewhere = p.key.with_extension("elsewhere");
    symlink(&elsewhere, &lock).expect("link");
    assert!(Store::open(&p.data, &p.key).is_err());
    assert!(!elsewhere.exists());
}

#[test]
fn another_schema_version_is_refused() {
    let p = Place::new();
    let s = p.create();
    let (k, v) = raw_get(&s, Table::Meta)
        .into_iter()
        .find(|(k, _)| k == b"schema")
        .expect("schema record under its plain key");
    drop(s);
    for version in [8u32, 11] {
        let s = p.open();
        raw_put(&s, Table::Meta, &k, &[&version.to_le_bytes(), &v[4..]].concat());
        drop(s);
        let opened = Store::open(&p.data, &p.key);
        assert!(matches!(opened, Err(Error::Schema { found, known: 10 }) if found == version));
        let db = redb::Database::open(p.data.join(DB_FILE)).expect("raw open");
        let tx = begin_write(&db).expect("tx");
        tx.open_table(definition(Table::Meta)).expect("table").insert(&k[..], &v[..]).expect("put");
        tx.commit().expect("commit");
    }
    p.open();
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
        "measure" => {
            let rchar = || {
                let io = fs::read_to_string("/proc/self/io").expect("io");
                io.lines().find_map(|l| l.strip_prefix("rchar: ")).expect("rchar").parse::<u64>().expect("bytes")
            };
            let before = rchar();
            let s = Store::open(&data, &key).expect("open");
            let read = rchar() - before;
            let file = fs::metadata(data.join(DB_FILE)).expect("size").len();
            assert!(s.payload() >= 4 << 20);
            println!("read={read} file={file}");
            assert!(read < file / 10, "read={read} file={file}");
        }
        "short key" => {
            use rustix::process::{setrlimit, Resource, Rlimit};
            // the write past it kills, as a crash in the middle
            setrlimit(Resource::Fsize, Rlimit { current: Some(16), maximum: Some(16) }).expect("limit");
            let _ = create_key_file(&key);
        }
        "machine" => {
            let s = Store::open(&data, &key).expect("open");
            s.abort_at(1, false);
            s.ensure_machine_key().expect("create");
        }
        "sending" => {
            let s = Store::open(&data, &key).expect("open");
            s.mark_part("a1", 0, PartMark::Sending).expect("sending");
            std::process::abort();
        }
        step => {
            let s = Store::open(&data, &key).expect("open");
            steps()[step.parse::<usize>().expect("index")].1(&s);
            // no destructor runs: redb and the lock are left as a crash leaves them
            std::process::abort();
        }
    }
}

fn child_command(p: &Place, step: &str) -> Command {
    let mut cmd = Command::new(std::env::current_exe().expect("exe"));
    cmd
        .args(["--exact", "store::tests::child", "--ignored"])
        .env("MB_DATA", &p.data)
        .env("MB_KEY", &p.key)
        .env("MB_STEP", step);
    cmd
}

fn run_child(p: &Place, step: &str) -> std::process::ExitStatus {
    child_command(p, step)
        .output()
        .expect("child")
        .status
}

fn large_store() -> Place {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["part"])).expect("answer");
    let text = "x".repeat(256 << 10);
    let batch: Vec<_> = (11..27).map(|i| msg(i, &text)).collect();
    s.commit_batch(27, &batch).expect("batch");
    p
}

fn measure_open(p: &Place) {
    let status = child_command(p, "measure").arg("--nocapture").status().expect("child");
    assert!(status.success());
}

#[test]
fn open_after_stop_reads_little() {
    measure_open(&large_store());
}

#[test]
fn open_after_kill_reads_little() {
    let p = large_store();
    let status = run_child(&p, "sending");
    assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(6));
    measure_open(&p);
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

/// A process dies after committing `sending`, then that commit is damaged on disk.
/// Not covered: header byte 9, see `begin_write`.
#[test]
fn a_damaged_newest_commit_never_brings_back_the_one_before() {
    const PAGE: usize = 4096;
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    drop(s);
    let old = p.raw();
    let status = run_child(&p, "sending");
    assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(6));
    let new = p.raw();
    let file = p.data.join(DB_FILE);
    let mark_after = |at: usize| {
        let mut bad = new.clone();
        bad[at] ^= 0xff;
        fs::write(&file, &bad).expect("damage");
        let s = Store::open(&p.data, &p.key).ok()?;
        // a read may only now meet the damage
        catch_unwind(AssertUnwindSafe(|| s.answer("a1"))).ok()?.ok()?.map(|o| o.parts[0].mark)
    };

    assert_eq!(marks(&p.open(), "a1"), [PartMark::Uncertain], "undamaged");

    // redb's header: byte 9 names the newest of the two commit slots at 64 and 192
    let slot = 64 + 128 * usize::from(new[9] & 1);
    assert_eq!(mark_after(slot + 20), None, "commit slot");

    let mut refused = 0;
    for page in 1..new.len() / PAGE {
        let range = page * PAGE..(page + 1) * PAGE;
        if old.get(range.clone()) == Some(&new[range.clone()]) {
            continue;
        }
        match mark_after(range.start + 8) {
            None => refused += 1,
            // a page the newest commit does not use
            Some(mark) => assert_eq!(mark, PartMark::Uncertain, "page {page}"),
        }
    }
    assert!(refused > 0);
}

/// A process forked elsewhere in the program holds a copy of the handle until it execs.
#[test]
fn closing_frees_the_lock_despite_a_copied_handle() {
    let p = Place::new();
    let s = p.create();
    let copy = s._lock.0.try_clone().expect("copy");
    drop(s);
    p.open();
    drop(copy);
}

// --- what the file and Debug show ---

#[test]
fn nothing_readable_in_the_raw_file() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("ans-visible", &["It arrives tomorrow"])).expect("answer");
    drop(s);
    let raw = p.raw();
    let id = CHAT.to_string();
    let (le, be) = (CHAT.to_le_bytes(), CHAT.to_be_bytes());
    for needle in [
        id.as_bytes(), &le, &be, TEXT.as_bytes(), b"parcel", b"Aurelia", b"Quillfeather",
        b"aurelia_q", b"It arrives", b"ans-visible", b"mrk_", b"0123456789abcdef", TOKEN.as_bytes(), b"tg1:", b"message_id",
    ] {
        let hit = raw.windows(needle.len()).any(|w| w == needle);
        assert!(!hit, "readable: {}", String::from_utf8_lossy(needle));
    }
}

#[test]
fn debug_shows_no_secret_and_no_customer_data() {
    let p = Place::new();
    let s = p.create();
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
    assert_eq!(s.commit_batch(3, &batch).expect("batch"), added(2));
    let before = s.inbox().expect("inbox");
    s.store_body(&before[0].key, &Private::new("{}"), 1).expect("body");
    let before = s.inbox().expect("inbox");
    assert_eq!(s.commit_batch(3, &batch).expect("refetch"), added(0));
    assert_eq!(s.inbox().expect("inbox"), before);
    let edit = NewMessage { edit_date: Some(77), ..msg(1, "one, corrected") };
    assert_eq!(s.commit_batch(4, &[edit]).expect("edit"), added(1));
}

fn edit(date: i64, text: &str) -> NewMessage {
    NewMessage { update_id: 1000 + date, edit_date: Some(date), ..msg(1, text) }
}

#[test]
fn an_edit_without_a_new_text_is_no_second_request() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(2, &[msg(1, TEXT)]).expect("batch");
    assert_eq!(s.commit_batch(3, &[edit(5, TEXT)]).expect("same text"), added(0));
    let key = first_key(&s);
    s.close_request(&key, Ended::Discarded).expect("close");
    s.delete_text(&key).expect("delete");
    drop(s);
    let s = p.open();
    assert_eq!(s.commit_batch(4, &[edit(6, TEXT)]).expect("after deletion"), added(0));
    assert_eq!(s.commit_batch(5, &[edit(7, "b")]).expect("change"), added(1));
    assert_eq!(s.commit_batch(6, &[edit(8, TEXT)]).expect("changed back"), added(1));
    assert_eq!(s.commit_batch(7, &[msg(2, TEXT)]).expect("another message"), added(1));
}

#[test]
fn every_change_within_one_second_is_its_own_request() {
    let p = Place::new();
    let s = p.create();
    let at = |update_id, text: &str| NewMessage { update_id, ..edit(100, text) };
    let batch = [msg(1, "A"), at(2, "B"), at(3, "C"), at(4, "B"), at(5, "B")];
    assert_eq!(s.commit_batch(6, &batch).expect("batch"), added(4));
    let texts: Vec<_> = s.inbox().expect("inbox").into_iter().filter_map(|m| m.text).collect();
    assert_eq!(texts, ["A", "B", "C", "B"].map(Private::new));
    let unchanged = NewMessage { update_id: 6, ..edit(101, "B") };
    assert_eq!(s.commit_batch(7, std::slice::from_ref(&unchanged)).expect("unchanged"), added(0));
    assert_eq!(s.commit_batch(8, &[at(7, "D")]).expect("change"), added(1));
    drop(s);
    let s = p.open();
    let all = [&batch[..], &[unchanged, at(7, "D")]].concat();
    assert_eq!(s.commit_batch(8, &all).expect("refetch"), added(0));
    assert_eq!(s.inbox().expect("inbox").len(), 5);
}

#[test]
fn the_replay_window_covers_a_full_batch_and_stays_bounded() {
    let p = Place::new();
    let s = p.create();
    let seen = || s.get::<Vec<Seen>>(Table::Meta, b"seen").expect("read").expect("window");
    s.commit_batch(1, &[msg(1, "A")]).expect("batch");
    let batch = |from: i64| -> Vec<_> { (from..from + 100).map(|n| edit(n, "A")).collect() };
    for from in [0, 100, 200, 300] {
        assert_eq!(s.commit_batch(from, &batch(from)).expect("unchanged"), added(0));
    }
    assert_eq!(seen().len(), SEEN_MAX);
    assert_eq!(s.commit_batch(400, &[edit(400, "B")]).expect("change"), added(1));
    // each of these would look like a change back to A
    assert_eq!(s.commit_batch(400, &batch(300)).expect("refetch"), added(0));
    assert_eq!(seen().len(), SEEN_MAX);
}

#[test]
fn only_active_customers_leave_messages() {
    let p = Place::new();
    let s = p.create();
    let from = |id| NewMessage { update_id: 10 + id, chat_id: TelegramId(id), ..msg(1, "stranger's words") };
    for (id, state) in [(5, CustomerState::Blocked), (6, CustomerState::Left)] {
        s.add_customer(&customer(id)).expect("add");
        s.set_customer_state(TelegramId(id), state).expect("state");
    }
    let got = s.commit_batch(9, &[from(4), from(5), msg(1, TEXT), from(6)]).expect("batch");
    assert_eq!(got, BatchResult { added: 1, refused: 3 });
    assert_eq!(s.offset().expect("offset"), Some(9));
    assert_eq!(s.inbox().expect("inbox").len(), 1);
    assert_eq!(raw_get(&s, Table::Versions).len(), 1, "no trace of the refused");
    // refused earlier, so an unchanged edit is new once the customer is active
    s.set_customer_state(TelegramId(5), CustomerState::Active).expect("state");
    let edited = NewMessage { edit_date: Some(3), ..from(5) };
    assert_eq!(s.commit_batch(10, &[edited]).expect("batch"), added(1));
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
        update_id: m.update_id,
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
    let again = NewMessage { update_id: 20, ..msg(2, "two") };
    assert!(s.commit_batch(9, &[msg(1, "one"), again, msg(3, "three")]).is_err());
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
    let c = customer(CHAT);
    assert!(matches!(s.update_profile(TelegramId(1), &profile("X")), Err(Error::Unknown("customer"))));
    s.set_customer_state(user_id, CustomerState::Blocked).expect("block");
    assert!(!s.add_customer(&c).expect("add again"), "an existing customer is not replaced");
    let renamed = Profile { first_name: Private::new("Aurelie"), last_name: None, username: None };
    s.update_profile(user_id, &renamed).expect("update");
    let want = Customer { user_id, profile: renamed, state: CustomerState::Blocked };
    assert_eq!(s.customer(user_id).expect("read"), Some(want.clone()));
    s.set_customer_state(user_id, CustomerState::Active).expect("unblock");
    assert_eq!(s.customers().expect("read"), vec![Customer { state: CustomerState::Active, ..want }]);
}

fn door_key(secret: &str) -> Private {
    Private::new(format!("mrk_0123456789abcdef_{secret}"))
}

#[test]
fn door_keys_keep_current_and_previous() {
    let p = Place::new();
    let s = p.create();
    assert_eq!(s.add_door_key(&door_key("k2")).expect("add"), 2);
    assert_eq!(s.add_door_key(&door_key("k3")).expect("add"), 3);
    assert_eq!(s.current_door_key().expect("read").expect("key").secret, door_key("k3"));
    assert_eq!(s.door_key(2).expect("read").expect("key").secret, door_key("k2"));
    assert_eq!(s.door_key(1).expect("read"), None);
}

#[test]
fn a_door_key_with_another_id_or_shape_is_refused() {
    let p = Place::new();
    let s = p.create();
    let other = Private::new("mrk_0123456789abcdee_first");
    assert!(matches!(s.add_door_key(&other), Err(Error::OtherDoorKey)));
    for bad in ["", "mrk_0123456789abcdef", "mrk_0123456789abcdef_", "mrk_0123_x", "0123456789abcdef_x"] {
        assert!(matches!(s.add_door_key(&Private::new(bad)), Err(Error::Malformed(_))), "{bad}");
    }
    let key = s.current_door_key().expect("read").expect("key");
    assert_eq!((key.generation, key.id.as_str(), key.secret.expose()), (1, "0123456789abcdef", KEY));
}

#[test]
fn renewals_keep_the_secret_of_an_unconfirmed_body() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(2, &[msg(1, TEXT)]).expect("batch");
    let key = first_key(&s);
    assert!(matches!(s.store_body(&key, &Private::new("{}"), 2), Err(Error::Unknown(_))));
    s.store_body(&key, &Private::new("{}"), 1).expect("body");
    for k in ["k2", "k3", "k4"] {
        s.add_door_key(&door_key(k)).expect("renew");
    }
    drop(s);
    let s = p.open();
    let generation = s.message(&key).expect("read").expect("message").body.expect("body").key_generation;
    let first = s.door_key(generation).expect("read").expect("kept");
    assert_eq!(first.secret.expose(), KEY);
    assert_eq!(s.door_key(2).expect("read"), None);
    // the door may forget the request, and then only this secret names it
    s.store_request_id(&key, "r1", 7).expect("confirmed");
    s.add_door_key(&door_key("k5")).expect("renew");
    assert!(s.door_key(1).expect("read").is_some(), "open");
    s.close_request(&key, Ended::Discarded).expect("close");
    s.add_door_key(&door_key("k6")).expect("renew");
    assert_eq!(s.door_key(1).expect("read"), None, "no longer needed");
}

#[test]
fn invitation_admits_only_one_of_two_concurrent_customers() {
    let s = Store::in_memory().expect("store");
    let (code, _) = s.create_invite(100, 200).expect("invite");
    let start = std::sync::Barrier::new(2);
    let redeem = |id| {
        start.wait();
        s.redeem_invite(code.expose(), 150, TelegramId(id), &profile("New")).expect("redeem")
    };
    let pair = std::thread::scope(|scope| {
        let other = scope.spawn(|| redeem(5));
        (redeem(6), other.join().expect("second customer"))
    });
    use Redeemed::{Admitted, Invalid};
    assert!(matches!(pair, (Admitted, Invalid) | (Invalid, Admitted)));
    assert_eq!(s.customers().expect("customers").len(), 1);
}

#[test]
fn invitation_revoke_races_redemption() {
    let s = Store::in_memory().expect("store");
    for n in 1..=64 {
        let (code, id) = s.create_invite(100, 200).expect("invite");
        let start = std::sync::Barrier::new(2);
        let pair = std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                start.wait();
                s.revoke_invite(&id)
            });
            start.wait();
            let result = s.redeem_invite(code.expose(), 150, TelegramId(n), &profile("New")).expect("redeem");
            (other.join().expect("revoke"), result)
        });
        match pair {
            (Ok(()), Redeemed::Invalid) => assert_eq!(state(&s, n), None),
            (Err(Error::Unknown("invitation")), Redeemed::Admitted) => {
                assert_eq!(state(&s, n), Some(CustomerState::Active));
            }
            _ => panic!("inconsistent revocation and redemption"),
        }
        assert!(s.invites(150).expect("list").is_empty());
    }
}

#[test]
fn invitation_revoked_after_expiry_stays_revoked_on_reopen() {
    let p = Place::new();
    let s = p.create();
    let (code, id) = s.create_invite(100, 200).expect("invite");
    assert!(s.invites(200).expect("list").is_empty());
    let commits = s.commits();
    let before = *commits.borrow();
    s.revoke_invite(&id).expect("revoke");
    assert_eq!(*commits.borrow(), before + 1);
    drop(s);
    let s = p.open();
    let result = s.redeem_invite(code.expose(), 199, TelegramId(5), &profile("New")).expect("late start");
    assert_eq!(result, Redeemed::Invalid);
    assert_eq!(state(&s, 5), None);
}

#[test]
fn invitation_already_used_cannot_be_revoked() {
    let s = Store::in_memory().expect("store");
    let (code, id) = s.create_invite(100, 200).expect("invite");
    let result = s.redeem_invite(code.expose(), 150, TelegramId(5), &profile("New")).expect("redeem");
    assert_eq!(result, Redeemed::Admitted);
    let commits = s.commits();
    assert!(matches!(s.revoke_invite(&id), Err(Error::Unknown("invitation"))));
    assert!(!commits.has_changed().expect("commit count"));
    assert_eq!(state(&s, 5), Some(CustomerState::Active));
}

#[test]
fn invitation_from_an_old_store_has_a_public_id() {
    let s = Store::in_memory().expect("store");
    let code = b"0123456789abcdef0123456789abcdef";
    s.write(|tx| tx.put(Table::Invites, code, &serde_json::json!({"expires_at": 200}))).expect("old invite");
    let key = s.sealer.record_key(Table::Invites, code);
    let id: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(s.invites(150).expect("list"), [(id.clone(), 200)]);
    s.revoke_invite(&id).expect("revoke");
    assert!(raw_get(&s, Table::Invites).is_empty());
}

#[test]
fn invitation_list_is_ordered_and_keeps_codes_private() {
    let s = Store::in_memory().expect("store");
    let made = s.create_invite(100, 300).expect("invite");
    assert!(!format!("{made:?}").contains(made.0.expose()));
    let (code, a) = made;
    let (_, b) = s.create_invite(100, 200).expect("earlier");
    let (_, c) = s.create_invite(100, 300).expect("same expiry");
    let commits = s.commits();
    for bad in ["", "invalid", &a[..15], code.expose()] {
        assert!(matches!(s.revoke_invite(bad), Err(Error::Unknown("invitation"))));
    }
    let list = s.invites(150).expect("list");
    assert!(!format!("{list:?}").contains(code.expose()));
    let mut same = [a, c];
    same.sort();
    let [first, last] = same;
    assert_eq!(list, [(b, 200), (first, 300), (last, 300)]);
    assert!(!commits.has_changed().expect("commit count"));
}

#[test]
fn an_invitation_admits_once() {
    let p = Place::new();
    let s = p.create();
    let (id, who) = (TelegramId(5), profile("Berta"));
    let (code, _) = s.create_invite(100, 200).expect("invite");
    assert!(code.expose().len() == 32 && code != s.create_invite(100, 200).expect("invite").0);
    let rows = raw_get(&s, Table::Invites);
    assert_eq!(rows.len(), 2);
    drop(s);
    let raw = p.raw();
    assert!(!raw.windows(32).any(|w| w == code.expose().as_bytes()), "code readable");
    let s = p.open();
    let redeem = |code: &str, now, id| s.redeem_invite(code, now, id, &who).expect("redeem");
    assert_eq!(redeem("0123", 150, id), Redeemed::Invalid, "unknown");
    assert_eq!(redeem(code.expose(), 200, id), Redeemed::Invalid, "expired");
    assert_eq!(s.customer(id).expect("read"), None);
    assert_eq!(raw_get(&s, Table::Invites), rows, "nothing changed");
    assert_eq!(redeem(code.expose(), 199, id), Redeemed::Admitted);
    let want = Customer { user_id: id, profile: who.clone(), state: CustomerState::Active };
    assert_eq!(s.customer(id).expect("read"), Some(want));
    assert_eq!(redeem(code.expose(), 150, TelegramId(6)), Redeemed::Invalid, "used");
    assert_eq!(s.customer(TelegramId(6)).expect("read"), None);
}

#[test]
fn an_invitation_is_kept_for_known_customers_and_brings_back_who_left() {
    let p = Place::new();
    let s = p.create();
    let id = TelegramId(CHAT);
    let (code, _) = s.create_invite(100, 200).expect("invite");
    let redeem = || s.redeem_invite(code.expose(), 150, id, &profile("New")).expect("redeem");
    let state = || s.customer(id).expect("read").expect("customer");
    assert_eq!(redeem(), Redeemed::AlreadyActive);
    s.set_customer_state(id, CustomerState::Blocked).expect("block");
    assert_eq!(redeem(), Redeemed::Blocked);
    assert_eq!(state(), Customer { state: CustomerState::Blocked, ..customer(CHAT) });
    s.set_customer_state(id, CustomerState::Left).expect("left");
    assert_eq!(redeem(), Redeemed::Admitted);
    assert_eq!(state(), Customer { profile: profile("New"), ..customer(CHAT) });
}

#[test]
fn expired_invitations_are_dropped() {
    let p = Place::new();
    let s = p.create();
    let invite = |now, end| s.create_invite(now, end).expect("invite").0;
    let (short, long, last) = (invite(100, 200), invite(100, 300), invite(200, 300));
    assert_eq!(raw_get(&s, Table::Invites).len(), 2);
    let redeem = |code: &Private, id| {
        s.redeem_invite(code.expose(), 150, TelegramId(id), &profile("New")).expect("redeem")
    };
    assert_eq!(redeem(&short, 5), Redeemed::Invalid);
    assert_eq!(redeem(&long, 6), Redeemed::Admitted);
    assert_eq!(redeem(&last, 7), Redeemed::Admitted);
}

#[test]
fn a_customer_is_removed_whole_and_only_when_settled() {
    let p = Place::new();
    let s = p.create();
    let other = NewMessage { chat_id: TelegramId(5), ..msg(1, "stays") };
    s.add_customer(&customer(5)).expect("add");
    s.commit_batch(2, &[other]).expect("batch");
    s.commit_batch(3, &[msg(2, "second"), msg(3, "third")]).expect("batch");
    let keys: Vec<_> = s.inbox().expect("inbox").into_iter().map(|m| m.key).collect();
    let count = |t| raw_get(&s, t).len();
    let refused = |state: &str| {
        let before = Table::ALL.map(|t| raw_get(&s, t));
        assert!(matches!(s.remove_customer(TelegramId(CHAT)), Err(Error::Illegal(_))), "{state}");
        assert_eq!(Table::ALL.map(|t| raw_get(&s, t)), before, "{state}: something changed");
    };
    s.close_request(&keys[1], Ended::Discarded).expect("close");
    refused("new");
    s.store_body(&keys[2], &Private::new("{}"), 1).expect("body");
    refused("submitting");
    s.store_request_id(&keys[2], "r1", 7).expect("id");
    refused("open");
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    refused("pending");
    s.mark_part("a1", 0, PartMark::Sending).expect("sending");
    refused("sending");
    s.mark_part("a1", 0, PartMark::Uncertain).expect("uncertain");
    refused("uncertain");
    s.mark_part("a1", 0, PartMark::Failed).expect("failed");
    refused("untold");
    let report = s.inbox().expect("inbox").pop().expect("report").key;
    s.close_request(&report, Ended::Lost).expect("close");
    s.settle_untold("a1").expect("settle");
    refused("unconfirmed");
    s.reply(|tx| tx.set_confirmed("a1")).expect("confirmed");
    s.remove_customer(TelegramId(CHAT)).expect("remove");
    assert_eq!(s.customers().expect("read"), [customer(5)]);
    // the other customer's message, and the report of the failed answer
    assert_eq!(s.inbox().expect("inbox").len(), 2);
    assert_eq!((count(Table::Requests), count(Table::Outbox), count(Table::Versions)), (0, 0, 1));
    assert_eq!(s.commit_batch(3, &[msg(2, "second")]).expect("refetch"), added(0));
    assert_eq!(s.commit_batch(5, &[msg(4, "fourth")]).expect("batch").refused, 1);
    assert!(matches!(s.remove_customer(TelegramId(CHAT)), Err(Error::Unknown("customer"))));
}

#[test]
fn a_body_is_stored_once_and_a_request_id_never_changes() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(2, &[msg(1, TEXT), msg(2, "b")]).expect("batch");
    let rows = s.inbox().expect("inbox");
    let (a, b) = (&rows[0].key, &rows[1].key);
    assert!(matches!(s.store_request_id(a, "r1", 7), Err(Error::Illegal(_))), "before a body");
    s.add_door_key(&door_key("k2")).expect("key");
    s.add_door_key(&door_key("k3")).expect("key");
    let body = Private::new("{ \"text\" : \"\\u00e4 ä\" }");
    s.store_body(a, &body, 3).expect("body");
    assert!(matches!(s.store_body(a, &Private::new("{}"), 4), Err(Error::Illegal(_))));
    let m = s.message(a).expect("read").expect("message");
    assert_eq!(m.body, Some(StoredBody { json: body, key_generation: 3, maybe_taken: true }));
    s.store_request_id(a, "r1", 7).expect("id");
    s.store_request_id(a, "r1", 7).expect("the same reply again");
    assert!(matches!(s.store_request_id(a, "r2", 7), Err(Error::Illegal(_))));
    s.store_body(b, &Private::new("{}"), 3).expect("body");
    assert!(matches!(s.store_request_id(b, "r1", 7), Err(Error::Illegal(_))), "id of another message");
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
    assert_eq!(s.commit_batch(11, &[msg(1, TEXT)]).expect("refetch"), added(0), "still known");
}

#[test]
fn a_request_without_answer_is_closed_once() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    s.close_request(&key, Ended::Discarded).expect("discarded at the door");
    assert!(matches!(s.close_request(&key, Ended::Discarded), Err(Error::Illegal(_))));
    assert!(matches!(s.store_body(&key, &Private::new("{}"), 1), Err(Error::Illegal(_))));
    s.delete_text(&key).expect("nothing to settle");
    assert!(s.store_answer(&answer("late", &["x"])).expect("late answer"));
    assert_eq!(s.message(&key).expect("read").expect("message").ended, None);
}

#[test]
fn a_request_without_answer_keeps_its_reason_and_no_text() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    s.close_request(&key, Ended::Expired).expect("close");
    drop(s);
    let m = p.open().message(&key).expect("read").expect("record stays");
    assert_eq!((m.text, m.body, m.state, m.ended), (None, None, InboxState::Closed, Some(Ended::Expired)));
}

fn record(s: &Store, key: &IdempotencyKey) -> InboxRecord {
    s.message(key).expect("read").expect("message")
}

/// One message whose body is stored and may be on its way.
fn submitting(s: &Store) -> IdempotencyKey {
    s.commit_batch(2, &[msg(1, TEXT)]).expect("batch");
    let key = first_key(s);
    assert!(s.store_body(&key, &Private::new("{}"), 1).expect("body"));
    key
}

#[test]
fn a_request_the_door_lost_is_sent_again_and_stays_itself() {
    let p = Place::new();
    let s = p.create();
    let key = submitting(&s);
    assert!(matches!(s.reopen_request(&key), Err(Error::Illegal(_))), "never taken");
    s.store_request_id(&key, "r1", 50).expect("id");
    s.reopen_request(&key).expect("reopen");
    drop(s);
    let s = p.open();
    let m = record(&s, &key);
    assert_eq!((m.state, m.missing, m.request_id.as_deref()), (InboxState::Submitting, true, Some("r1")));
    assert_eq!(m.body.map(|b| (b.key_generation, b.maybe_taken)), Some((1, true)));
    assert!(matches!(s.rekey_body(&key, 1), Err(Error::Illegal(_))), "was taken with its key");
    assert!(matches!(s.store_request_id(&key, "r2", 60), Err(Error::Illegal(_))), "another id");
    assert_eq!(s.request("r2").expect("read"), None);
    s.store_request_id(&key, "r1", 60).expect("the same id");
    let m = record(&s, &key);
    assert_eq!((m.state, m.missing, m.received_at), (InboxState::Open, true, Some(60)));
    assert!(matches!(s.reopen_request(&key), Err(Error::Illegal(_))), "only once");
    s.looked_up(&key, false).expect("found");
    assert!(!record(&s, &key).missing);
    s.reopen_request(&key).expect("lost another time");
}

#[test]
fn an_answer_during_the_repeat_keeps_its_request() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    s.reopen_request(&key).expect("reopen");
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    let m = record(&s, &key);
    assert_eq!((m.state, m.request_id.as_deref()), (InboxState::Closed, Some("r1")));
    assert!(matches!(s.delete_text(&key), Err(Error::Illegal(_))), "answer not settled");
    s.mark_part("a1", 0, PartMark::Failed).expect("failed");
    s.delete_text(&key).expect("delete");
    assert!(s.answer("a1").expect("read").expect("answer").parts[0].text.is_none());
}

#[test]
fn a_body_is_stored_and_sent_again_only_for_an_active_customer() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(2, &[msg(1, TEXT)]).expect("batch");
    let key = first_key(&s);
    for state in [CustomerState::Blocked, CustomerState::Left] {
        s.set_customer_state(TelegramId(CHAT), state).expect("state");
        assert!(!s.store_body(&key, &Private::new("{}"), 1).expect("held"));
        let m = record(&s, &key);
        assert_eq!((m.state, m.body), (InboxState::New, None));
    }
    s.set_customer_state(TelegramId(CHAT), CustomerState::Active).expect("state");
    assert!(s.store_body(&key, &Private::new("{}"), 1).expect("body"));
    assert_eq!(s.not_taken(&key).expect("refused"), None);
    s.set_customer_state(TelegramId(CHAT), CustomerState::Blocked).expect("state");
    assert!(!s.send_again(&key).expect("held"));
    let maybe = || record(&s, &key).body.expect("body").maybe_taken;
    assert!(!maybe());
    s.set_customer_state(TelegramId(CHAT), CustomerState::Active).expect("state");
    assert!(s.send_again(&key).expect("again"));
    assert!(maybe(), "known before it goes out");
}

#[test]
fn a_message_on_its_way_is_closed_once_the_door_has_spoken() {
    let waiting = |s: &Store| {
        let r: CustomerRecord = s.get(Table::Customers, &CHAT.to_le_bytes()).expect("read").expect("customer");
        (r.waiting, r.waiting_bytes)
    };
    let why = Ended::Withdrawn;
    let setup = |p: &Place| {
        let s = p.create();
        let key = submitting(&s);
        assert!(!s.close_request(&key, why).expect("close"), "remembered");
        drop(s);
        let s = p.open();
        let m = record(&s, &key);
        assert_eq!((m.state, m.closing, m.text.is_some()), (InboxState::Submitting, Some(why), true));
        (s, key)
    };
    let closed = |s: &Store, key: &IdempotencyKey| {
        let m = record(s, key);
        assert_eq!((m.state, m.ended, m.closing), (InboxState::Closed, Some(why), None));
        assert_eq!((m.text, m.body), (None, None));
        assert_eq!(waiting(s), (0, 0));
    };
    let p = Place::new();
    let (s, key) = setup(&p);
    assert_eq!(s.store_request_id(&key, "r1", 7).expect("taken after all"), Some(why));
    closed(&s, &key);
    assert_eq!(s.request("r1").expect("read").expect("request").key, key);
    assert_eq!(record(&s, &key).request_id.as_deref(), Some("r1"));
    let p = Place::new();
    let (s, key) = setup(&p);
    assert_eq!(s.not_taken(&key).expect("refused"), Some(why));
    closed(&s, &key);
    let p = Place::new();
    let (s, key) = setup(&p);
    assert_eq!(s.leave_undecided(&key).expect("dead key"), Some(why));
    closed(&s, &key);
    let p = Place::new();
    let (s, key) = setup(&p);
    s.end_request(&key, Ended::TooLarge).expect("refused for good");
    assert_eq!((record(&s, &key).ended, record(&s, &key).closing), (Some(Ended::TooLarge), None));
    // nothing is on its way
    let p = Place::new();
    let s = p.create();
    let key = submitting(&s);
    s.not_taken(&key).expect("refused");
    assert!(s.close_request(&key, why).expect("at once"));
    closed(&s, &key);
}

#[test]
fn a_dead_key_leaves_the_decision_to_the_operator() {
    let p = Place::new();
    let s = p.create();
    let key = submitting(&s);
    s.add_door_key(&door_key("k2")).expect("renew");
    assert!(matches!(s.rekey_body(&key, 2), Err(Error::Illegal(_))), "maybe taken");
    assert_eq!(s.leave_undecided(&key).expect("undecided"), None);
    drop(s);
    let s = p.open();
    assert_eq!(record(&s, &key).state, InboxState::Undecided);
    assert!(record(&s, &key).text.is_some());
    assert!(matches!(s.remove_customer(TelegramId(CHAT)), Err(Error::Illegal(_))));
    s.rekey_body(&key, 1).expect("the same key once more");
    let m = record(&s, &key);
    assert_eq!((m.state, m.body.map(|b| b.maybe_taken)), (InboxState::Submitting, Some(true)), "as before");
    s.leave_undecided(&key).expect("undecided");
    s.rekey_body(&key, 2).expect("sent again on request");
    let m = record(&s, &key);
    let body = m.body.expect("body");
    assert_eq!((m.state, body.key_generation, body.maybe_taken), (InboxState::Submitting, 2, false));
    assert!(s.send_again(&key).expect("again"));
    s.leave_undecided(&key).expect("undecided");
    assert!(s.close_request(&key, Ended::Lost).expect("given up"));
    let r: CustomerRecord = s.get(Table::Customers, &CHAT.to_le_bytes()).expect("read").expect("customer");
    assert_eq!((r.waiting, r.waiting_bytes), (0, 0));
}

#[test]
fn an_undecided_body_keeps_its_key_over_renewals() {
    let p = Place::new();
    let s = p.create();
    let key = submitting(&s);
    s.leave_undecided(&key).expect("undecided");
    for (i, secret) in ["k2", "k3", "k4"].into_iter().enumerate() {
        assert_eq!(s.add_door_key(&door_key(secret)).expect("renew"), i as u32 + 2);
    }
    assert_eq!(s.renew_door_key(&door_key("first"), true).expect("back"), 5);
    s.rekey_body(&key, 5).expect("sent again on request");
    let body = record(&s, &key).body.expect("body");
    assert_eq!((body.key_generation, body.maybe_taken), (5, true), "the same secret, so only a repeat");
}

#[test]
fn what_a_submit_tells_is_one_commit() {
    for (answered, ended) in [(true, None), (false, Some(Ended::Discarded)), (false, None)] {
        let p = Place::new();
        let s = p.create();
        let key = submitting(&s);
        let commits = *s.commits().borrow();
        assert_eq!(s.accepted(&key, "r1", 7, answered, ended).expect("accepted"), ended);
        assert_eq!(*s.commits().borrow(), commits + 1);
        let m = record(&s, &key);
        assert_eq!((m.request_id.as_deref(), m.answered, m.ended), (Some("r1"), answered, ended));
    }
}

#[test]
fn only_the_first_refusals_are_certain() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    assert!(matches!(s.not_taken(&key), Err(Error::Illegal(_))), "open");
    assert!(matches!(s.leave_undecided(&key), Err(Error::Illegal(_))), "open");
    s.reopen_request(&key).expect("reopen");
    assert!(matches!(s.not_taken(&key), Err(Error::Illegal(_))), "was taken");
    assert!(matches!(s.leave_undecided(&key), Err(Error::Illegal(_))), "was taken");
}

#[test]
fn a_request_sent_again_waits_again() {
    let s = Place::new().create();
    let waiting = || {
        let r: CustomerRecord = s.get(Table::Customers, &CHAT.to_le_bytes()).expect("read").expect("customer");
        (r.waiting, r.waiting_bytes)
    };
    let key = open_request(&s);
    s.commit_batch(12, &[msg(2, "ab")]).expect("batch");
    assert_eq!(waiting(), (1, 2));
    s.reopen_request(&key).expect("reopen");
    assert_eq!(waiting(), (2, 2 + TEXT.len()));
    s.store_request_id(&key, "r1", 7).expect("id");
    s.looked_up(&key, false).expect("found");
    assert_eq!(waiting(), (1, 2));
    // the answer can come before the door's reply
    s.reopen_request(&key).expect("reopen");
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    assert_eq!(waiting(), (1, 2));
}

#[test]
fn a_body_can_move_to_a_newer_key() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(2, &[msg(1, TEXT)]).expect("batch");
    let key = first_key(&s);
    s.add_door_key(&door_key("k2")).expect("renew");
    assert!(matches!(s.rekey_body(&key, 2), Err(Error::Illegal(_))), "no body");
    s.store_body(&key, &Private::new("{}"), 1).expect("body");
    assert!(matches!(s.rekey_body(&key, 2), Err(Error::Illegal(_))), "maybe taken");
    s.not_taken(&key).expect("refused");
    assert!(matches!(s.rekey_body(&key, 3), Err(Error::Unknown(_))));
    s.rekey_body(&key, 2).expect("rekey");
    drop(s);
    let s = p.open();
    let body = s.message(&key).expect("read").expect("message").body.expect("body");
    assert_eq!((body.json.expose(), body.key_generation), ("{}", 2));
    s.store_request_id(&key, "r1", 7).expect("id");
    assert!(matches!(s.rekey_body(&key, 1), Err(Error::Illegal(_))), "no longer being sent");
}

#[test]
fn every_commit_is_counted() {
    let p = Place::new();
    let s = p.create();
    let mut commits = s.commits();
    commits.borrow_and_update();
    s.inbox().expect("read");
    assert!(!commits.has_changed().expect("open"), "a read");
    s.commit_batch(2, &[msg(1, TEXT)]).expect("batch");
    assert!(commits.has_changed().expect("open"));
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
            |s| assert_eq!(s.commit_batch(11, &[msg(1, TEXT)]).expect("batch"), added(1)),
            |s| {
                assert_eq!(s.offset().expect("offset"), Some(11));
                assert_eq!(s.inbox().expect("inbox")[0].text, Some(Private::new(TEXT)));
                assert_eq!(state(s), InboxState::New);
            },
        ),
        (
            "body",
            |s| assert!(s.store_body(&first_key(s), &Private::new("{\"a\": 1}"), 1).expect("body")),
            |s| {
                let body = s.inbox().expect("inbox")[0].body.clone().expect("body");
                assert_eq!((body.json.expose(), body.key_generation), ("{\"a\": 1}", 1));
                let sent_with = s.door_key(body.key_generation).expect("read").expect("key");
                assert_eq!(sent_with.secret.expose(), KEY);
                assert_eq!(state(s), InboxState::Submitting);
            },
        ),
        (
            "request id",
            |s| assert_eq!(s.store_request_id(&first_key(s), "r1", 7).expect("id"), None),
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

/// Process death only: the kernel still holds what was written, so this says nothing
/// about a power loss.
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

// --- intake steps ---

const CAP: WaitingCap = WaitingCap { messages: 3, bytes: 100 };

fn from(id: i64, message_id: i64, text: &str) -> IntakeOp {
    IntakeOp::Message(NewMessage { chat_id: TelegramId(id), ..msg(message_id, text) })
}

/// Each op as an update of its own, numbered from `first`.
fn intake_from(s: &Store, first: i64, ops: &[IntakeOp]) -> IntakeResult {
    let steps: Vec<_> =
        ops.iter().zip(first..).map(|(op, update_id)| IntakeStep { update_id, at: 7, ops: vec![op.clone()] }).collect();
    s.commit_intake(Cursor { offset: first + ops.len() as i64, received_at: 50 }, &steps, CAP).expect("intake")
}

fn state(s: &Store, id: i64) -> Option<CustomerState> {
    s.customer(TelegramId(id)).expect("read").map(|c| c.state)
}

#[test]
fn intake_admits_and_takes_messages_in_one_commit() {
    let p = Place::new();
    let s = p.create();
    let (code, _) = s.create_invite(100, 200).expect("invite");
    let redeem = |id, code: &Private| IntakeOp::Redeem {
        user_id: TelegramId(id),
        code: code.clone(),
        at: 150,
        profile: profile("Bertram"),
    };
    let ops = [from(8, 1, "early"), redeem(8, &code), from(8, 3, "hello"), redeem(9, &code), from(9, 1, "me too")];
    let r = intake_from(&s, 7, &ops);
    let want = IntakeResult { added: 1, refused: 2, admitted: vec![TelegramId(8)], dropped: vec![] };
    assert_eq!(r, want);
    assert_eq!((state(&s, 8), state(&s, 9)), (Some(CustomerState::Active), None));
    assert_eq!(s.inbox().expect("inbox")[0].message_id, 3);
    assert_eq!(s.cursor().expect("cursor"), Some(Cursor { offset: 12, received_at: 50 }));
    // the whole batch again: what was refused stays refused, now that 8 is a customer
    let before = plain(&s);
    assert_eq!(intake_from(&s, 7, &ops), IntakeResult::default());
    assert_eq!(plain(&s), before);
    drop(s);
    let s = p.open();
    assert_eq!(intake_from(&s, 7, &ops), IntakeResult::default());
    // the same id a week later is another update
    let step = IntakeStep { update_id: 7, at: 700_000, ops: vec![from(8, 9, "again")] };
    let r = s.commit_intake(Cursor { offset: 8, received_at: 700_000 }, &[step], CAP).expect("intake");
    assert_eq!(r.added, 1);
}

#[test]
fn intake_never_lifts_an_operators_block() {
    let s = Place::new().create();
    let id = TelegramId(CHAT);
    let next = std::cell::Cell::new(1);
    let go = |op: IntakeOp| {
        intake_from(&s, next.replace(next.get() + 1), &[op]);
        state(&s, CHAT).expect("customer")
    };
    assert_eq!(go(IntakeOp::Left(id)), CustomerState::Left);
    assert_eq!(go(IntakeOp::Returned(id)), CustomerState::Active);
    s.set_customer_state(id, CustomerState::Blocked).expect("block");
    assert_eq!(go(IntakeOp::Left(id)), CustomerState::Blocked);
    assert_eq!(go(IntakeOp::Returned(id)), CustomerState::Blocked);
}

#[test]
fn intake_refreshes_a_profile_and_leaves_no_trace_of_strangers() {
    let s = Place::new().create();
    let who = |id| IntakeOp::Profile { user_id: TelegramId(id), profile: profile("Renamed") };
    intake_from(&s, 1, &[who(CHAT)]);
    let known = s.customer(TelegramId(CHAT)).expect("read").expect("customer");
    assert_eq!(known.profile, profile("Renamed"));
    let before = plain(&s);
    let bad = IntakeOp::Redeem {
        user_id: TelegramId(5),
        code: Private::new("guess"),
        at: 1,
        profile: profile("X"),
    };
    let ops = [who(5), IntakeOp::Left(TelegramId(5)), IntakeOp::Returned(TelegramId(5)), bad, from(5, 1, "hi")];
    assert_eq!(intake_from(&s, 2, &ops), IntakeResult { refused: 1, ..Default::default() });
    let mut after = plain(&s);
    let mut known = before;
    // the two records every batch replaces hold numbers and times only
    for key in [&b"cursor"[..], b"seen"] {
        let key = (Table::Meta.name(), s.sealer.record_key(Table::Meta, key).to_vec());
        known.remove(&key);
        let text = String::from_utf8(after.remove(&key).expect("record")).expect("json");
        let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "[]{},:\"_".contains(c);
        assert!(text.chars().all(word) && !text.contains("chat") && !text.contains("user"), "{text}");
    }
    assert_eq!(after, known);
}

/// Every record, opened. Meta's schema entry is not sealed like the rest.
fn plain(s: &Store) -> std::collections::BTreeMap<(&'static str, Vec<u8>), Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    for t in Table::ALL {
        for (k, v) in raw_get(s, t).into_iter().filter(|(k, _)| k != b"schema") {
            let value = s.sealer.open(t, &k, &v).expect("open").to_vec();
            out.insert((t.name(), k), value);
        }
    }
    out
}

#[test]
fn a_blocked_customer_keeps_the_old_profile() {
    let p = Place::new();
    let s = p.create();
    let id = TelegramId(CHAT);
    s.set_customer_state(id, CustomerState::Blocked).expect("block");
    let before = plain(&s);
    let blocked = s.customer(id).expect("read");
    let ops = [IntakeOp::Profile { user_id: id, profile: profile("Renamed") }, from(CHAT, 1, "hi")];
    assert_eq!(intake_from(&s, 1, &ops).refused, 1);
    let key = ("customers", s.sealer.record_key(Table::Customers, &CHAT.to_le_bytes()).to_vec());
    assert_eq!(plain(&s)[&key], before[&key]);
    drop(s);
    assert_eq!(p.open().customer(id).expect("read"), blocked);
}

/// A record that does not open stands for a long history: reading it would fail.
#[test]
fn intake_never_reads_the_whole_inbox() {
    let s = Place::new().create();
    open_request(&s);
    let (key, _) = raw_get(&s, Table::Inbox).remove(0);
    raw_put(&s, Table::Inbox, &key, b"broken");
    assert!(s.inbox().is_err());
    let r = intake_from(&s, 100, &[from(5, 50, "stranger"), from(CHAT, 51, "customer")]);
    assert_eq!((r.refused, r.added), (1, 1));
}

#[test]
fn the_cap_drops_and_counts_for_one_customer_only() {
    let p = Place::new();
    let s = p.create();
    s.add_customer(&customer(8)).expect("customer");
    let ops = [
        from(CHAT, 1, "a"),
        from(CHAT, 2, "b"),
        from(CHAT, 3, "c"),
        from(CHAT, 4, "d"),
        from(8, 1, "other"),
        from(CHAT, 5, "e"),
        // known: neither added nor dropped
        from(CHAT, 3, "c"),
    ];
    let r = intake_from(&s, 1, &ops);
    let two = vec![Dropped { user_id: TelegramId(CHAT), count: 2 }];
    assert_eq!(r, IntakeResult { added: 4, dropped: two.clone(), ..Default::default() });
    drop(s);
    let s = p.open();
    assert_eq!(s.dropped().expect("dropped"), two);
    assert_eq!(intake_from(&s, 1, &ops), IntakeResult::default(), "a replay drops nothing twice");
    // the door took one: room again, also for an edit with the text that was dropped
    let key = s.inbox().expect("inbox")[0].key.clone();
    s.store_body(&key, &Private::new("{}"), 1).expect("body");
    let r = intake_from(&s, 20, &[from(CHAT, 4, "d")]);
    assert_eq!((r.added, r.dropped.len()), (0, 1), "still waiting for the door's reply");
    s.store_request_id(&key, "r1", 7).expect("request");
    let r = intake_from(&s, 21, &[from(CHAT, 4, "d")]);
    assert_eq!((r.added, r.dropped.len()), (1, 0));
    assert_eq!(s.dropped().expect("dropped")[0].count, 3);
}

#[test]
fn the_cap_counts_bytes_and_goes_with_the_customer() {
    let s = Place::new().create();
    let sixty = "x".repeat(60);
    let ops = [from(CHAT, 1, &sixty), from(CHAT, 2, &sixty), from(CHAT, 3, &"y".repeat(40))];
    let r = intake_from(&s, 1, &ops);
    assert_eq!((r.added, r.dropped), (2, vec![Dropped { user_id: TelegramId(CHAT), count: 1 }]));
    for m in s.inbox().expect("inbox") {
        s.close_request(&m.key, Ended::Discarded).expect("close");
    }
    // both closings freed their bytes, and only once
    let r = intake_from(&s, 10, &[from(CHAT, 4, &sixty), from(CHAT, 5, &"y".repeat(40)), from(CHAT, 6, "z")]);
    assert_eq!((r.added, r.dropped.len()), (2, 1));
    // someone who left and came back by invitation still has the same waiting
    s.set_customer_state(TelegramId(CHAT), CustomerState::Left).expect("left");
    let (code, _) = s.create_invite(1, 100).expect("invite");
    s.redeem_invite(code.expose(), 5, TelegramId(CHAT), &profile("Back")).expect("redeem");
    assert_eq!(intake_from(&s, 20, &[from(CHAT, 7, "z")]).dropped.len(), 1);
    for m in s.inbox().expect("inbox").iter().filter(|m| m.state != InboxState::Closed) {
        s.close_request(&m.key, Ended::Discarded).expect("close");
    }
    s.remove_customer(TelegramId(CHAT)).expect("remove");
    assert_eq!(s.dropped().expect("dropped"), vec![]);
}

mod answers;
mod load;
mod operator;

#[test]
fn backup_accepts_a_closed_body_without_its_old_generation() {
    let p = Place::new();
    let s = p.create();
    s.set_bot_name("bridge_bot").expect("bot name");
    s.start_lineage(&Lineage::new().expect("random")).expect("finish");
    let key = open_request(&s);
    s.store_answer(&answer("a", &["pending"])).expect("answer");
    for key in ["second", "third"] {
        s.add_door_key(&door_key(key)).expect("renew");
    }
    assert!(s.door_key(1).expect("generation").is_none());
    let m = s.message(&key).expect("read").expect("message");
    assert_eq!(m.state, InboxState::Closed);
    assert_eq!(m.body.expect("body").key_generation, 1);
    s.check_records().expect("retired generation");
}

#[test]
fn backup_checks_links_counts_and_setup() {
    let s = Store::in_memory().expect("store");
    s.set_up(&Bot { id: 42, token: Private::new(TOKEN) }, "bot", &Private::new(KEY), false).expect("setup");
    s.start_lineage(&Lineage::new().expect("random")).expect("finish");
    s.add_customer(&customer(CHAT)).expect("customer");
    let key = open_request(&s);
    s.store_answer(&answer("a", &["pending"])).expect("answer");
    s.commit_batch(12, &[msg(2, TEXT)]).expect("waiting");
    let waiting = s.inbox().expect("inbox").pop().expect("waiting");
    s.store_body(&waiting.key, &Private::new("{}"), 1).expect("body");
    s.create_invite(1, 2).expect("invite");
    s.shelve(&NewAnswer { request_id: "unknown".into(), ..answer("b", &["later"]) }).expect("shelf");
    s.check_records().expect("valid");
    let id = CHAT.to_le_bytes();
    for (table, name) in [
        (Table::Inbox, key.as_str().as_bytes()), (Table::Requests, b"r1"), (Table::Outbox, b"a"),
        (Table::Customers, &id), (Table::Meta, b"outgoing"), (Table::Meta, b"lineage"),
        (Table::Meta, b"bot_name"), (Table::Meta, b"bot"), (Table::Meta, b"door_keys"),
    ] {
        let copy = s.copy().expect("copy");
        let tx = begin_write(&copy.db).expect("write");
        let k = copy.sealer.record_key(table, name);
        tx.open_table(definition(table)).expect("table").remove(k.as_slice()).expect("remove");
        tx.commit().expect("commit");
        assert!(copy.check_records().is_err(), "missing {table:?}");
    }
    for table in Table::ALL {
        let copy = s.copy().expect("copy");
        let (k, _) = raw_get(&copy, table).pop().expect("row");
        let blob = copy.sealer.seal(table, &k, b"false").expect("seal");
        raw_put(&copy, table, &k, &blob);
        assert!(copy.check_records().is_err(), "malformed {table:?}");
    }
    let change = |f: fn(&Tx) -> Result<()>| {
        let copy = s.copy().expect("copy");
        copy.write(f).expect("change");
        assert!(copy.check_records().is_err());
    };
    change(|tx| {
        let id = CHAT.to_le_bytes();
        let mut c: CustomerRecord = tx.need(Table::Customers, &id, "customer")?;
        c.waiting_bytes += 1;
        tx.put(Table::Customers, &id, &c)
    });
    change(|tx| {
        let mut r: RequestRecord = tx.need(Table::Requests, b"r1", "request")?;
        r.answers.clear();
        tx.put(Table::Requests, b"r1", &r)
    });
    change(|tx| {
        let inbox = tx.all::<InboxRecord>(Table::Inbox)?;
        let mut m = inbox.into_iter().find(|m| m.state == InboxState::Submitting).expect("body");
        m.body.as_mut().expect("body").key_generation = 8;
        tx.put_message(&m)
    });
    change(|tx| tx.put(Table::Meta, b"outgoing", &["a", "a"]));
}

#[test]
fn backup_allows_reports_to_outlive_their_customer_and_request() {
    let p = Place::new();
    let s = p.create();
    s.set_bot_name("bridge_bot").expect("bot name");
    s.start_lineage(&Lineage::new().expect("random")).expect("finish");
    let key = open_request(&s);
    s.end_request(&key, Ended::Expired).expect("expire");
    let report = s.inbox().expect("messages").pop().expect("report");
    assert!(report.report.is_some());
    s.store_body(&report.key, &Private::new("{}"), 1).expect("body");
    s.store_request_id(&report.key, "r2", 9).expect("taken");
    assert_eq!(s.clean_up(i64::MAX, &mut Sweep::default(), 10).expect("clean up"), 1);
    s.check_records().expect("version and report left");
    s.remove_customer(TelegramId(CHAT)).expect("remove");
    s.check_records().expect("report left");
}

#[test]
fn backup_requires_a_finished_setup_and_a_known_format() {
    let p = Place::new();
    let s = p.create();
    s.set_up(&s.bot().expect("read").expect("bot"), "bot", &Private::new(KEY), false).expect("setup");
    let file = p.key.with_file_name("archive");
    drop(s);
    assert!(backup::make(&p.data, &p.key, &file).is_err());
    assert!(!file.exists());
    let s = p.open();
    s.start_lineage(&s.first_lineage().expect("read").expect("first")).expect("finish");
    let future = serde_json::json!({"version": 2, "made_at": 1});
    s.write(|tx| tx.put(Table::Meta, b"backup", &future)).expect("future mark");
    drop(s);
    let source = p.data.join(DB_FILE);
    let err = backup::restore(&p.data, &p.key, &source, true).expect_err("newer format");
    assert!(err.to_string().contains("newer version"));
    let (_, report) = backup::make(&p.data, &p.key, &file).expect("fresh mark");
    assert_ne!(report["made_at"], 1);
}

#[test]
fn backup_seals_the_digest_and_detects_a_missing_invite_or_version() {
    use sha2::{Digest, Sha256};

    let p = Place::new();
    let s = p.create();
    s.set_bot_name("bridge_bot").expect("bot name");
    s.start_lineage(&Lineage::new().expect("random")).expect("finish");
    open_request(&s);
    s.create_invite(1, 2).expect("invite");
    let mut hash = Sha256::new();
    for t in Table::ALL {
        for (k, v) in raw_get(&s, t) {
            hash.update(t.name());
            for bytes in [k, v] {
                hash.update((bytes.len() as u32).to_le_bytes());
                hash.update(bytes);
            }
        }
    }
    drop(s);
    let file = p.key.with_file_name("archive");
    backup::make(&p.data, &p.key, &file).expect("backup");
    let original = fs::read(&file).expect("archive");
    fs::remove_file(p.data.join(DB_FILE)).expect("lose original");
    for table in [Table::Invites, Table::Versions] {
        let db = redb::Database::open(&file).expect("open archive");
        let tx = begin_write(&db).expect("write");
        tx.open_table(definition(table)).expect("table").pop_first().expect("remove").expect("row");
        tx.commit().expect("commit");
        db.close().expect("close");
        for verify in [true, false] {
            assert!(backup::restore(&p.data, &p.key, &file, verify).is_err(), "missing {table:?}");
            assert!(!p.data.join(DB_FILE).exists());
        }
        fs::write(&file, &original).expect("reset");
    }
    fs::rename(&file, p.data.join(DB_FILE)).expect("inspect archive");
    let mark: serde_json::Value = p.open().get(Table::Meta, b"backup").expect("read").expect("mark");
    assert_eq!(mark["sha256"], serde_json::json!(hash.finalize().as_slice()));
}

#[test]
fn payload_tracks_only_committed_rows() {
    let p = Place::new();
    let s = p.create();
    let check = || assert_eq!(s.payload(), s.sum_rows().expect("raw sum"));
    check();
    let before = s.payload();
    let aborted: Result<()> = s.write(|tx| {
        tx.remove(Table::Customers, &CHAT.to_le_bytes())?;
        Err(Error::Illegal("abort"))
    });
    assert!(aborted.is_err());
    assert_eq!(before, s.payload());
    s.create_invite(1, 2).expect("short");
    let (_, id) = s.create_invite(2, 4).expect("replace");
    check();
    s.revoke_invite(&id).expect("revoke");
    check();
    let key = open_request(&s);
    s.renew_door_key(&Private::new("mrk_0123456789abcdef_second"), false).expect("renew");
    check();
    s.close_request(&key, Ended::Discarded).expect("close");
    s.clean_up(i64::MAX, &mut Sweep::default(), 100).expect("sweep");
    check();
    s.remove_customer(TelegramId(CHAT)).expect("remove");
    check();
    let end = s.payload();
    drop(s);
    assert_eq!(p.open().payload(), end);
}

mod index;

#[test]
fn export_and_admission_in_both_orders() {
    for first in [true, false] {
        let place = Place::new();
        let s = place.create();
        let (code, id) = s.create_invite(1, 100).expect("invite");
        let user_id = TelegramId(99);
        let op = IntakeOp::Redeem { user_id, code, at: 2, profile: customer(99).profile };
        let start = |s: &Store, update_id| {
            let step = IntakeStep { update_id, at: 2, ops: vec![op.clone()] };
            let cursor = Cursor { offset: update_id + 1, received_at: 3 };
            s.commit_intake(cursor, &[step], crate::flow::intake::WAITING_CAP).expect("intake").admitted
        };
        if !first {
            assert_eq!(start(&s, 1), [user_id]);
        }
        let list = s.export().expect("export");
        assert_eq!(list.customers.len(), if first { 1 } else { 2 });
        drop(s);
        let s = place.open();
        assert_eq!(s.exported_at().expect("note"), Some(list.made_at));
        assert_eq!(s.compare_index().expect("index with note"), IndexCheck::Ok);
        assert!(s.create_invite(3, 100).is_err());
        if first {
            assert!(start(&s, 1).is_empty());
            assert!(s.customer(user_id).expect("read").is_none());
            assert_eq!(s.invites(4).expect("open"), [(id, 100)]);
            s.undo_export().expect("undo");
            assert_eq!(s.compare_index().expect("index after undo"), IndexCheck::Ok);
            assert_eq!(start(&s, 2), [user_id]);
        }
    }
}
mod email;
mod mode;
mod teams;
