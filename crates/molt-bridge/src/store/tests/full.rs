use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::flow::intake::{decide, WAITING_CAP};
use crate::net::{Client, Dialer};
use crate::store::create_key_file;
use crate::telegram::{Api, Poller};
use crate::testing::telegram::{FakeTelegram, Person, BOT_ID, TOKEN};

#[tokio::test]
async fn full_disk_replays_only_uncommitted_updates() {
    let dir = tempfile::tempdir().expect("directory");
    let (data, key) = (dir.path().join("data"), dir.path().join("key"));
    create_key_file(&key).expect("key");
    let s = Store::create(&data, &key).expect("create");
    s.set_bot(&Bot { id: BOT_ID, token: Private::new(TOKEN) }).expect("bot");
    let t = FakeTelegram::start().await;
    let who = Person::new(8, "Kai");
    let (code, _) = s.create_invite(t.now(), t.now() + 60).expect("invite");
    t.message(&who, &format!("/start {}", code.expose()));
    t.message(&who, "before");
    let client = Client::new(&t.origin(), Dialer::loopback()).expect("client");
    let api = Arc::new(Api::new(client, Private::new(TOKEN)).expect("api"));
    let poll = |offset| api.get_updates(offset, 100, Duration::ZERO);
    let batch = poll(None).await.expect("first poll");
    let cursor = Cursor { offset: batch.next_offset.expect("offset"), received_at: t.now() };
    s.commit_intake(cursor, &decide(batch.updates), WAITING_CAP).expect("first batch");
    let offset = s.offset().expect("offset");
    let before = s.inbox().expect("before");
    let bytes = s.payload();
    drop(s);

    let file = File::options().read(true).write(true).open(data.join(DB_FILE)).expect("file");
    let full = Arc::new(AtomicBool::new(false));
    let backend = Failing { file: redb::backends::FileBackend::new(file), full: full.clone() };
    let db = startup_builder().create_with_backend(backend).expect("database");
    let s = Store::start(unlock(&data, &key).expect("unlock"), db, lock(&data).expect("lock")).expect("start");
    let s = Arc::new(s);
    t.message(&who, "one");
    t.message(&who, "two");
    full.store(true, Ordering::Relaxed);
    let poller = Poller::new(api.clone(), s.clone(), Default::default()).with_clock(t.clock());
    let (_stop, stopped) = watch::channel(false);
    let run = poller.run(stopped, || true, |_| panic!("failed batch reported as stored"));
    let error = tokio::time::timeout(Duration::from_secs(5), run).await.expect("ended").expect_err("commit");
    assert!(matches!(error, Error::Db(e) if matches!(*e, redb::Error::Io(ref io) if io.kind() == std::io::ErrorKind::StorageFull)));
    assert_eq!(s.payload(), bytes);
    drop((poller, s));

    let s = Store::open(&data, &key).expect("reopen");
    assert_eq!(s.offset().expect("unchanged"), offset);
    assert_eq!(s.inbox().expect("unchanged"), before);
    let batch = poll(offset).await.expect("repeat");
    let cursor = Cursor { offset: batch.next_offset.expect("offset"), received_at: t.now() };
    let steps = decide(batch.updates);
    for added in [2, 0] {
        assert_eq!(s.commit_intake(cursor, &steps, WAITING_CAP).expect("commit").added, added);
    }
    assert_eq!(s.inbox().expect("after").len(), 3);
    assert_eq!(s.payload(), s.sum_rows().expect("raw sum"));
}

#[derive(Debug)]
struct Failing {
    file: redb::backends::FileBackend,
    full: Arc<AtomicBool>,
}

type Io<T> = std::result::Result<T, redb::BackendError>;

impl redb::StorageBackend for Failing {
    fn len(&self) -> Io<u64> {
        self.file.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Io<()> {
        self.file.read(offset, out)
    }
    fn set_len(&self, len: u64) -> Io<()> {
        self.file.set_len(len)
    }
    fn sync_data(&self) -> Io<()> {
        self.file.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Io<()> {
        if self.full.load(Ordering::Relaxed) {
            return Err(redb::BackendError::Io(std::io::ErrorKind::StorageFull.into()));
        }
        self.file.write(offset, data)
    }
    fn try_lock_range(&self, start: std::ops::Bound<u64>, end: std::ops::Bound<u64>) -> Io<bool> {
        self.file.try_lock_range(start, end)
    }
    fn close(&self) -> Io<()> {
        self.file.close()
    }
}
