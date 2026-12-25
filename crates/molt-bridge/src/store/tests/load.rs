use std::time::Instant;

use redb::{ReadableDatabase, ReadableTableMetadata};

use super::*;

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

    let count = |s: &Store| {
        let tx = s.db.begin_read().expect("read");
        tx.open_table(definition(Table::Unfinished)).expect("unfinished").len().expect("count")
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
    let start = Instant::now();
    let s = p.open();
    let rebuild = start.elapsed();
    assert_eq!(s.payload(), bytes);
    assert_eq!(count(&s), unfinished);
    println!("open={open:?} commit={commit:?} status={status:?} submit={submit:?} answers={answers:?} \
        unfinished={unfinished} rebuild={rebuild:?}");
}

#[tokio::test]
async fn closed_history_does_not_add_reads() {
    async fn reads(n: i64) -> [usize; 3] {
        let p = Place::new();
        let s = p.create();
        let batch: Vec<_> = (1..=n+5).map(|id| msg(id, TEXT)).collect();
        s.commit_batch(n + 6, &batch).expect("batch");
        s.write(|tx| {
            let mut rows: Vec<InboxRecord> = tx.all(Table::Inbox)?;
            assert_eq!(rows.len(), n as usize + 5);
            for m in rows.iter_mut().take(n as usize) {
                tx.close(m, Ended::Withdrawn)?;
                tx.put_message(m)?;
            }
            Ok(())
        }).expect("close");
        let s = std::sync::Arc::new(s);
        let count = || seal::READS.with(|n| n.replace(0));
        count();
        crate::flow::submit::round(s.clone());
        let submit = count();
        crate::flow::answers::round(s.clone());
        let answers = count();
        crate::control::time_status(std::sync::Arc::try_unwrap(s).expect("store"), &p.data).await;
        let status = count();
        println!("closed={n} submit={submit} answers={answers} status={status}");
        [submit, answers, status]
    }
    let small = reads(500).await;
    assert!(small.iter().all(|&n| (5..20).contains(&n)));
    assert_eq!(small, reads(5000).await);
}
