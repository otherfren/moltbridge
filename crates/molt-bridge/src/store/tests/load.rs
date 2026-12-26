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
