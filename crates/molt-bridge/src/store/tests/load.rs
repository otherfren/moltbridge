use std::time::Instant;

use redb::{ReadableDatabase, ReadableTableMetadata};

use super::*;

/// Peak memory in MB since the last call.
fn peak() -> u64 {
    let status = fs::read_to_string("/proc/self/status").expect("status");
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:")).expect("peak");
    fs::write("/proc/self/clear_refs", "5").expect("reset");
    line.trim_end_matches("kB").trim().parse::<u64>().expect("kB") / 1024
}

#[tokio::test]
#[ignore = "fills a disk store to MOLT_LOAD_MB (default 1024)"]
async fn storage_load() {
    let mb = std::env::var("MOLT_LOAD_MB").unwrap_or_else(|_| "1024".into()).parse::<u64>().expect("MB");
    let close_all = std::env::var("MOLT_LOAD_CLOSED").as_deref() == Ok("1");
    let target = mb.checked_mul(1 << 20).expect("size");
    assert!(target > 0);
    let p = Place::new();
    let s = p.create();
    let mut largest = 0.0_f64;
    let mut sample = |phase: &str| {
        let payload = s.payload();
        let file = Store::file_bytes(&p.data).expect("allocated bytes");
        let factor = file as f64 / payload as f64;
        largest = largest.max(factor);
        if !phase.is_empty() {
            println!("phase={phase} payload={payload} file={file} factor={factor:.3} largest={largest:.3}");
        }
    };
    let mut n = 0;
    let mut closed = 0;
    let mut pending = Vec::new();
    for phase in ["fill", "refill"] {
        let start = n;
        while n == start || s.payload() < target {
            let mut batch = Vec::new();
            for _ in 0..100 {
                n += 1;
                let id = (n - 1) / 50 + 1;
                if n % 50 == 1 {
                    s.add_customer(&customer(id)).expect("customer");
                }
                let len = (n * 7919 % 4096 + 1) as usize;
                let text = if n % 3 == 0 { "語" } else { "x" };
                batch.push(NewMessage { chat_id: TelegramId(id), ..msg(n, &text.repeat(len)) });
            }
            s.commit_batch(n + 1, &batch).expect("intake");
            sample("");
            // The timed commit adds the fiftieth unfinished message.
            let later = if close_all { batch.split_off(51) } else { Vec::new() };
            for m in pending.iter().chain(&batch).filter(|m| close_all || m.message_id % 5 == 0) {
                let key = s.sealer.idempotency_key(42, m);
                let body = serde_json::json!({
                    "idempotency_key": key.as_str(), "text": m.text.as_ref().expect("text").expose(),
                    "json": {"v": 1, "source": "telegram", "kind": "message", "sent_at": m.date}
                });
                s.store_body(&key, &Private::new(body.to_string()), 1).expect("body");
                s.store_request_id(&key, &format!("r{}", m.message_id), m.date).expect("taken");
                if close_all || m.message_id % 50 != 0 {
                    assert!(s.close_request(&key, Ended::Discarded).expect("close"));
                    closed += 1;
                }
            }
            pending = later;
            sample("");
        }
        sample(phase);
        if phase == "fill" {
            let mut sweep = Sweep::default();
            while closed > 0 {
                closed -= s.clean_up(i64::MAX, &mut sweep, 500).expect("delete");
                sample("");
            }
            sample("deleted");
        }
    }
    let bytes = s.payload();
    let filling = peak();
    // what a kill leaves
    let (file, copy) = (p.data.join(DB_FILE), p.data.with_extension("copy"));
    fs::copy(&file, &copy).expect("copy");
    drop(s);
    fs::rename(&copy, &file).expect("replace");
    let start = Instant::now();
    let s = p.open();
    let killed = start.elapsed();
    drop(s);
    let start = Instant::now();
    let s = p.open();
    let open = start.elapsed();
    assert_eq!(s.payload(), bytes);
    let start = Instant::now();
    s.commit_batch(n + 2, &[msg(n + 1, TEXT)]).expect("commit");
    let commit = start.elapsed();
    let s = std::sync::Arc::new(s);
    let start = Instant::now();
    crate::flow::submit::round(s.clone());
    let submit = start.elapsed();
    let start = Instant::now();
    crate::flow::answers::round(s.clone());
    let answers = start.elapsed();
    let status = crate::control::time_status(std::sync::Arc::try_unwrap(s).expect("store"), &p.data).await;

    let running = peak();

    let count = |s: &Store| {
        let tx = s.db.begin_read().expect("read");
        let mut n = tx.open_table(definition(Table::Unfinished)).expect("unfinished").len().expect("count");
        db::index::each_waiting(&tx, &s.sealer, |row| n += row.len() as u64).expect("waiting");
        n
    };
    let s = p.open();
    let unfinished = count(&s);
    if close_all {
        assert_eq!(unfinished, 50);
    }
    let bytes = s.payload();
    let tx = begin_write(&s.db).expect("write");
    for t in Table::INDEX {
        tx.delete_table(definition(t)).expect("drop");
    }
    tx.commit().expect("drop index");
    drop(s);
    peak();
    let start = Instant::now();
    let s = p.open();
    let rebuild = start.elapsed();
    let rebuilding = peak();
    assert_eq!(s.payload(), bytes);
    assert_eq!(count(&s), unfinished);
    println!("open={open:?} killed={killed:?} commit={commit:?} status={status:?} submit={submit:?} answers={answers:?} \
        unfinished={unfinished} rebuild={rebuild:?}");
    println!("peak MB filling={filling} running={running} rebuilding={rebuilding}");
}

const HISTORY: i64 = 60_000;

/// Closed messages `from..to` as they lie after their request ended, every second one answered. Every
/// `HISTORY * 2 / 3` the ids repeat as edits. Leaves no index.
pub(super) fn closed_history(s: &Store, from: i64, to: i64) {
    let tx = begin_write(&s.db).expect("write");
    for t in Table::INDEX {
        tx.delete_table(definition(t)).expect("drop");
    }
    for n in from..to {
        let edits = HISTORY * 2 / 3;
        let id = n % edits;
        let m = NewMessage { chat_id: TelegramId(id / 50 + 1), update_id: n, edit_date: (n >= edits).then_some(n), ..msg(id, "") };
        let (key, id) = (s.sealer.idempotency_key(42, &m), format!("{n:032x}"));
        let row = |t: Table, id: &[u8], value: serde_json::Value| {
            let k = s.sealer.record_key(t, id);
            let blob = s.sealer.seal(t, &k, value.to_string().as_bytes()).expect("seal");
            tx.open_table(definition(t)).expect("table").insert(k.as_slice(), blob.as_slice()).expect("insert");
        };
        let answered = n % 2 == 0;
        row(Table::Inbox, key.as_str().as_bytes(), serde_json::json!({
            "seq": 2 * n, "key": key.as_str(), "chat_id": m.chat_id, "message_id": m.message_id, "date": m.date,
            "edit_date": m.edit_date, "reply_to": null, "text": null, "omitted": null, "body": null,
            "request_id": id, "received_at": m.date, "missing": false, "answered": false, "state": InboxState::Closed,
            "closing": null, "ended": if answered { None } else { Some(Ended::Discarded) }, "closed_at": m.date, "report": null,
        }));
        row(Table::Requests, id.as_bytes(), serde_json::json!({
            "request_id": id, "key": key.as_str(), "chat_id": m.chat_id, "message_id": m.message_id,
            "answers": if answered { vec![&id] } else { vec![] },
        }));
        if answered {
            row(Table::Outbox, id.as_bytes(), serde_json::json!({
                "seq": 2 * n + 1, "id": id, "request_id": id, "chat_id": m.chat_id, "is_answer": true,
                "parts": [{"text": null, "mark": PartMark::Sent { message_id: Some(n + (1 << 40)) }}],
                "holds": true, "signs": 1, "confirmed": true, "reported": false, "told": false,
            }));
        }
    }
    tx.commit().expect("commit");
}

fn child(p: &Place) -> Command {
    let mut c = Command::new(std::env::current_exe().expect("exe"));
    c.args(["--exact", "store::tests::load::rebuild_child", "--ignored", "--nocapture"]);
    c.env("MB_DATA", &p.data).env("MB_KEY", &p.key);
    c
}

#[test]
#[ignore = "child process of the tests below"]
fn rebuild_child() {
    let dir = |name| PathBuf::from(std::env::var_os(name).expect("set by the parent"));
    let stop = std::env::var_os("MB_ABORT").is_some();
    let mut last = (0, 0);
    let s = Store::open_with(&dir("MB_DATA"), &dir("MB_KEY"), &mut |done, total| {
        assert!((done == last.0 + 1 || last == (total, total)) && (total == last.1 || done == 1));
        last = (done, total);
        if stop && done * 10 > total * 9 {
            std::process::abort();
        }
        true
    }).expect("open");
    assert!(last.0 == last.1 && last.0 > 0, "{last:?}");
    println!("peak={}", peak());
    s.assert_index();
    println!("peak={}", peak());
}

#[test]
fn neither_rebuild_nor_comparison_holds_the_closed_history() {
    let p = Place::new();
    closed_history(&p.create(), 1, HISTORY);
    // far enough for pages of the index to lie in the file already
    let killed = child(&p).env("MB_ABORT", "1").output().expect("child");
    assert_eq!(std::os::unix::process::ExitStatusExt::signal(&killed.status), Some(6));
    let db = redb::Database::open(p.data.join(DB_FILE)).expect("after the kill");
    assert!(db.begin_read().expect("read").open_table(definition(Table::Totals)).is_err(), "half an index");
    drop(db);
    let out = child(&p).output().expect("child");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}");
    let peaks: Vec<u64> = text.lines().filter_map(|l| l.split("peak=").nth(1)).map(|mb| mb.parse().expect("MB")).collect();
    assert!(peaks.len() == 2 && peaks.iter().all(|&mb| mb < 50), "{peaks:?} MB");
}

/// SHA-256 over the opened rows of the index.
fn index_digest(s: &Store) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let tx = s.db.begin_read().expect("read");
    for t in Table::INDEX {
        for row in tx.open_table(definition(t)).expect("table").iter().expect("rows") {
            let (k, v) = row.expect("row");
            hash.update(k.value());
            hash.update(Sha256::digest(&*s.sealer.open(t, k.value(), v.value()).expect("open")));
        }
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
#[ignore = "fills MOLT_LOAD_DIR up to MOLT_LOAD_MB (default 1024) of closed history, then makes its index anew"]
fn storage_rebuild() {
    let dir = PathBuf::from(std::env::var_os("MOLT_LOAD_DIR").expect("MOLT_LOAD_DIR"));
    let mb = std::env::var("MOLT_LOAD_MB").map_or(1024, |v| v.parse::<u64>().expect("MB"));
    let (data, key) = (dir.join("data"), dir.join("bridge.key"));
    if !key.exists() {
        fs::create_dir_all(&dir).expect("directory");
        create_key_file(&key).expect("key");
        Store::create(&data, &key).expect("create");
    }
    let s = Store::open(&data, &key).expect("open");
    let rows = || s.db.begin_read().expect("read").open_table(definition(Table::Inbox)).expect("inbox").len().expect("rows");
    while s.sum_rows().expect("bytes") < mb << 20 {
        let n = rows() as i64;
        closed_history(&s, n, n + 50_000);
    }
    closed_history(&s, 0, 0);
    let (rows, payload) = (rows(), s.sum_rows().expect("bytes"));
    drop(s);
    peak();
    let start = Instant::now();
    let s = Store::open(&data, &key).expect("rebuild");
    let took = start.elapsed();
    println!("messages={rows} payload={payload} rebuild={took:?} peak_mb={} index={}", peak(), index_digest(&s));
}

#[tokio::test]
async fn closed_history_does_not_add_reads() {
    async fn reads(n: i64) -> [usize; 3] {
        let p = Place::new();
        let s = p.create();
        let history: Vec<_> = (1..=n).map(|id| msg(id, TEXT)).collect();
        for batch in history.chunks(20) {
            s.commit_batch(batch.last().expect("batch").update_id + 1, batch).expect("batch");
            s.write(|tx| {
                for new in batch {
                    let key = s.sealer.idempotency_key(42, new);
                    let mut m = tx.message(&key)?.expect("message");
                    tx.close(&mut m, Ended::Withdrawn)?;
                    tx.put_message(&m)?;
                }
                Ok(())
            }).expect("close");
        }
        let batch: Vec<_> = (n+1..=n+5).map(|id| msg(id, TEXT)).collect();
        s.commit_batch(n + 6, &batch).expect("batch");
        round_reads(s, &p).await
    }
    let small = reads(500).await;
    assert!(small[0] > 0 && small[1] == 0 && small[2] > 0);
    assert!(small.iter().all(|&n| n < 20));
    assert_eq!(small, reads(5000).await);
}

async fn round_reads(s: Store, p: &Place) -> [usize; 3] {
    let s = std::sync::Arc::new(s);
    let count = || seal::READS.with(|n| n.replace(0));
    count();
    crate::flow::submit::round(s.clone());
    let submit = count();
    crate::flow::answers::round(s.clone());
    let answers = count();
    crate::control::time_status(std::sync::Arc::try_unwrap(s).expect("store"), &p.data).await;
    let status = count();
    println!("submit={submit} answers={answers} status={status}");
    [submit, answers, status]
}

#[tokio::test]
async fn backlog_does_not_add_reads() {
    async fn reads(n: i64) -> [usize; 3] {
        let p = Place::new();
        let s = p.create();
        open_request(&s);
        for id in 1..=20 {
            s.add_customer(&customer(id)).expect("customer");
        }
        let batch: Vec<_> = (0..20*n).map(|i| NewMessage {
            chat_id: TelegramId(1 + i % 20), ..msg(i + 11, TEXT)
        }).collect();
        assert_eq!(s.commit_batch(20*n + 11, &batch).expect("batch"), added(batch.len()));
        round_reads(s, &p).await
    }
    assert_eq!(reads(5).await, reads(100).await);
}

#[test]
fn a_closed_message_gives_its_pages_back() {
    use redb::ReadableTable;
    let p = Place::new();
    let s = p.create();
    for n in 0..20 {
        s.add_customer(&customer(n + 1)).expect("customer");
        let batch: Vec<_> = (1..=20).map(|i| NewMessage {
            chat_id: TelegramId(n + 1), ..msg(20 * n + i, &"x".repeat(4000))
        }).collect();
        s.commit_batch(20 * n + 21, &batch).expect("batch");
        for new in &batch {
            s.write(|tx| {
                let mut m = tx.message(&s.sealer.idempotency_key(42, new))?.expect("message");
                tx.close(&mut m, Ended::Withdrawn)?;
                tx.put_message(&m)
            }).expect("close");
        }
    }
    assert_eq!(s.payload(), s.sum_rows().expect("raw sum"));
    let tx = begin_write(&s.db).expect("write");
    let table = tx.open_table(definition(Table::Inbox)).expect("inbox");
    let bytes: usize = table.iter().expect("rows").map(|r| r.map(|(k, v)| k.value().len() + v.value().len()).expect("row")).sum();
    let pages = table.stats().expect("stats").leaf_pages() * 4096;
    assert!(pages < 3 * bytes as u64, "{pages} for {bytes}");
}
