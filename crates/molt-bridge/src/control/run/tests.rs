use super::*;
use crate::control::{commands::Request, show, storage::MB};
use crate::store::{create_key_file, Bot, CustomerState, Private, TelegramId};
use crate::testing::door::{key, FakeDoor};
use crate::testing::telegram::{FakeTelegram, Person, BOT_ID, TOKEN};

fn setup(dir: &std::path::Path, t: &FakeTelegram, d: &FakeDoor) -> Bridge {
    let path = dir.join("config.toml");
    let config = format!(
        "door = '{}'\ntelegram = '{}'\ntor = 'off'\ndata_dir = '{}/data'\nkey_file = '{}/key'",
        d.origin(), t.origin(), dir.display(), dir.display(),
    );
    std::fs::write(&path, config).expect("config");
    let config = Config::load(&path).expect("load");
    create_key_file(&config.key_file).expect("key");
    let store = Store::create(&config.data_dir, &config.key_file).expect("create");
    let bot = Bot { id: BOT_ID, token: Private::new(TOKEN) };
    store.set_bot(&bot).expect("bot");
    store.add_door_key(&Private::new(key(0))).expect("door");
    bridge(config, store, bot).expect("bridge")
}

#[test]
fn progress_of_the_index_is_a_line_every_few_seconds() {
    let start = Instant::now();
    let mut next = start + PROGRESS;
    let mut at = |s, done| indexing(start + Duration::from_secs(s), &mut next, done, 90).map(|l| l.to_string());
    assert_eq!(at(4, 10), None);
    assert_eq!(at(6, 20).as_deref(), Some("level=info event=making_index done=20 total=90"));
    assert_eq!(at(10, 30), None);
    assert!(at(11, 40).is_some());
}

const SHORT: Duration = Duration::from_millis(10);

#[test]
#[ignore = "child process of the test below"]
fn stopped_child() {
    let ended = Err(Fail::new("no space left"));
    let term = || rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::TERM).expect("signal");
    let waited = block_on(async {
        for taken in [true, false] {
            let mut signals = Signals::new().unwrap_or_else(|e| panic!("{}", e.text));
            term();
            if taken {
                signals.ended().await;
            }
            let wait = await_room(&ended, &mut signals, || Some(0), SHORT);
            tokio::time::timeout(Duration::from_secs(5), wait).await.expect("still waiting for room");
        }
    });
    assert!(waited.is_ok());

    let told = block_on(async {
        let mut signals = Signals::new().unwrap_or_else(|e| panic!("{}", e.text));
        let told = heard(&mut signals, move |stop| {
            assert!(!stop.load(Ordering::Relaxed));
            term();
            let start = Instant::now();
            while !stop.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(SHORT);
            }
            stop.load(Ordering::Relaxed)
        }).await;
        told && signals.asked
    });
    assert!(told.is_ok_and(|told| told), "not told of a stop in the middle of the work");
}

/// In a process of its own: the signal reaches every test of one.
#[test]
fn a_stop_is_heard_during_blocking_work_and_ends_the_wait_for_room_also_if_it_came_first() {
    let mut child = std::process::Command::new(std::env::current_exe().expect("exe"));
    let out = child.args(["--exact", "control::run::tests::stopped_child", "--ignored"]).output().expect("child");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
}

#[tokio::test]
async fn disk_pause_stops_intake_and_shows_in_status() {
    let dir = tempfile::tempdir().expect("directory");
    let (t, d) = (FakeTelegram::start().await, FakeDoor::start().await);
    let mut b = setup(dir.path(), &t, &d);
    b.disk = |_| Some((63 * MB, 1000 * MB));
    let b = Arc::new(b);
    let (stop, stopped) = watch::channel(false);
    let test = async {
        let mut checked = b.checked.subscribe();
        drop(checked.wait_for(|v| *v).await.expect("checked"));
        tokio::time::sleep(3 * SHORT).await;
        assert!(t.polls().is_empty());
        let s = b.clone().answer(Request::Status {}).await;
        assert_eq!(s["storage"]["state"], "paused");
        assert_eq!(s["storage"]["reason"], "disk");
        assert_eq!(s["storage"]["disk_min_free"], 100 * MB);
        assert_eq!(s["storage"]["remaining"], 0);
        let text = show::text(&Request::Status {}, &s);
        assert!(text.contains("paused (disk) - 0 of 10240 MB used, 63 MB free - Telegram keeps updates for 24 hours"), "{text}");
        stop.send_replace(true);
    };
    let pace = telegram::Pace { storage: SHORT, ..Default::default() };
    let work = async { tokio::join!(telegram_updates(&b, stopped, pace), test).0.expect("updates") };
    tokio::time::timeout(Duration::from_secs(5), work).await.expect("pause");
}

#[tokio::test]
async fn budget_pause_allows_answers_and_resumes_at_the_same_offset() {
    let dir = tempfile::tempdir().expect("directory");
    let (t, d) = (FakeTelegram::start().await, FakeDoor::start().await);
    let mut b = setup(dir.path(), &t, &d);
    b.config.budget = 750_000;
    b.disk = |_| None;
    let b = Arc::new(b);
    let (a, other) = (Person::new(7, "Mira"), Person::new(8, "Kai"));
    for who in [&a, &other] {
        let (code, _) = b.store.create_invite(t.now(), t.now() + 100).expect("invite");
        t.message(who, &format!("/start {}", code.expose()));
    }
    for _ in 0..110 {
        t.message(&a, &"a".repeat(1000));
    }
    for _ in 0..30 {
        t.message(&other, &"b".repeat(4096));
    }
    let (stop, stopped) = watch::channel(false);
    let test = async {
        let mut commits = b.store.commits();
        drop(commits.wait_for(|_| b.store.inbox().expect("inbox").len() == 130).await.expect("both batches"));
        tokio::time::sleep(3 * SHORT).await;
        let s = b.clone().answer(Request::Status {}).await;
        assert_eq!(s["storage"]["reason"], "budget");
        assert!(s["storage"]["disk_free"].is_null());
        assert_eq!(s["dropped_since_start"], 10);
        let offset = b.store.offset().expect("paused offset");
        assert_eq!(t.polls().len(), 2);
        let last = t.message(&other, "during pause");
        b.store.set_customer_state(TelegramId(a.id), CustomerState::Blocked).expect("block");
        let taken = async {
            drop(commits.wait_for(|_| !d.requests().is_empty()).await.expect("submitted"));
            d.answer(&d.requests()[0].id);
            let sent = async {
                drop(commits.wait_for(|_| !t.sent().is_empty()).await.expect("sent"));
                assert_eq!(t.sent()[0].chat_id, other.id);
                assert!(!t.sent()[0].text.is_empty());
                assert_eq!(t.polls().len(), 2);
                assert_eq!(b.store.offset().expect("same"), offset);
                b.store.remove(TelegramId(a.id), true).expect("remove");
                drop(commits.wait_for(|_| b.store.offset().expect("advanced") != offset).await.expect("resumed"));
                assert_eq!(t.polls()[2].offset, offset);
                let s = b.clone().answer(Request::Status {}).await;
                assert_eq!(s["storage"]["state"], "ok");
                assert_eq!(s["dropped"], 0);
                assert_eq!(s["dropped_since_start"], 10);
                assert_eq!(b.store.inbox().expect("inbox").iter().filter(|m| m.message_id == last).count(), 1);
                stop.send_replace(true);
            };
            tokio::join!(answers(&b, stopped.clone()), sent).0.expect("answers");
        };
        tokio::join!(submits(&b, stopped.clone()), taken).0.expect("submits");
    };
    let pace = telegram::Pace { storage: SHORT, ..Default::default() };
    let work = async { tokio::join!(telegram_updates(&b, stopped.clone(), pace), test).0.expect("updates") };
    tokio::time::timeout(Duration::from_secs(10), work).await.expect("recovery");
}

#[tokio::test]
async fn switch_check_observes_disk_pause_without_changing_it() {
    let dir = tempfile::tempdir().expect("directory");
    let (t, d) = (FakeTelegram::start().await, FakeDoor::start().await);
    let mut b = setup(dir.path(), &t, &d);
    Marker::new(&b.config.marker_file).expect("marker").start(&b.store).expect("lineage");
    b.disk = |_| Some((63 * MB, 1000 * MB));
    let b = Arc::new(b);
    let report = b.clone().answer(Request::SwitchCheck { key: None }).await;
    assert_eq!(report["checks"][0]["detail"], "paused - disk");
    assert_eq!(*b.storage_state.lock().expect("storage"), crate::control::storage::State::Ok);

    // a running bridge resumes later than a stopped one starts: `switch` runs stopped
    use crate::control::storage::{Reason, State};
    let mut b = Arc::into_inner(b).expect("alone");
    b.disk = |_| Some((72 * MB, 1000 * MB));
    *b.storage_state.lock().expect("storage") = State::Paused(Reason::Disk);
    let b = Arc::new(b);
    assert_eq!(b.storage().state, State::Paused(Reason::Disk));
    let report = b.clone().answer(Request::SwitchCheck { key: None }).await;
    assert_ne!(report["checks"][0]["detail"], "paused - disk", "{report}");
    assert_eq!(*b.storage_state.lock().expect("storage"), State::Paused(Reason::Disk));
}
