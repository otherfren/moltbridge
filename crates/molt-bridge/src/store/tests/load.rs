use std::time::Instant;

use super::*;

#[tokio::test]
#[ignore = "fills a disk store to MOLT_LOAD_MB (default 1024)"]
async fn storage_load() {
    let mb = std::env::var("MOLT_LOAD_MB").unwrap_or_else(|_| "1024".into()).parse::<u64>().expect("MB");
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
            for m in batch.iter().filter(|m| m.message_id % 5 == 0) {
                let key = s.sealer.idempotency_key(42, m);
                let body = serde_json::json!({
                    "idempotency_key": key.as_str(), "text": m.text.as_ref().expect("text").expose(),
                    "json": {"v": 1, "source": "telegram", "kind": "message", "sent_at": m.date}
                });
                s.store_body(&key, &Private::new(body.to_string()), 1).expect("body");
                s.store_request_id(&key, &format!("r{}", m.message_id), m.date).expect("taken");
                if m.message_id % 50 != 0 {
                    assert!(s.close_request(&key, Ended::Discarded).expect("close"));
                    closed += 1;
                }
            }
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
    let status = crate::control::time_status(s, &p.data).await;
    println!("open={open:?} commit={commit:?} status={status:?}");
}
