use serde_json::{json, Value};

use super::*;
use crate::bridge::{self as b, AdmissionState as A, Dao};
use crate::store::mode::Access;
use crate::teams::{read, Own, Read};
use crate::testing::dao::FakeDao;

const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BOT: &str = "00000000000000b4";
const INVITE: &str = "00000000000000c4";
const API: &str = "mrk_0123456789abcdef_first";
const ACCOUNT: &str = "11111111-2222-4333-8444-555555555555/aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const URL: &str = "https://smba.trafficmanager.net/amer/";
const UNTIL: u64 = 1_700_000_000;

async fn found(p: &Place) -> (Store, FakeDao) {
    let mut s = Store::create(&p.data, &p.key).expect("create");
    s.start_lineage(&Lineage::new().expect("lineage")).expect("start");
    let d = FakeDao::new(RID, API);
    d.bot_of("teams", BOT, ACCOUNT, [3; 32], API, &s.ensure_machine_key().expect("identity").public());
    d.invite(BOT, INVITE, &Private::new(code()), UNTIL);
    let row = d.bots().await.expect("bots").bots.pop().expect("bot");
    s.found_bridge(RID, row, Access { key: Private::new(API), credential: Private::new("secret") }).expect("founded");
    s.customers_whole().expect("listed");
    (s, d)
}

fn code() -> String {
    "ab".repeat(32)
}

/// A call from person `who`, the `n`th second.
fn call(who: u8, n: u64, more: Value) -> b::Inbound {
    let (tenant, app) = ACCOUNT.split_once('/').expect("account");
    let mut v = json!({
        "type": "message", "id": (1_600_000_000_000 + n * 1000).to_string(), "serviceUrl": URL, "channelId": "msteams",
        "timestamp": format!("2023-01-01T00:00:{n:02}Z"),
        "from": {"name": "Ada Example", "aadObjectId": format!("99999999-8888-4777-8666-5555555555{who:02}")},
        "conversation": {"conversationType": "personal", "id": format!("a:{who}")},
        "recipient": {"id": format!("28:{app}")}, "channelData": {"tenant": {"id": tenant}},
    });
    v.as_object_mut().expect("object").extend(more.as_object().expect("object").clone());
    match read(v.to_string().as_bytes(), URL, &Own::of(ACCOUNT).expect("own")) {
        Read::Step(step) => step,
        _ => panic!("no step"),
    }
}

fn take(s: &Store, step: b::Inbound) -> (usize, usize) {
    s.bridge_intake(b::Mark::Teams, &[step]).expect("intake")
}

fn text(s: &str) -> Value {
    json!({ "text": s })
}

fn colleague() -> Option<(Private, Private)> {
    Some((Private::new("Ada E."), Private::new("ada@example.org")))
}

#[tokio::test]
async fn strangers_leave_the_store_byte_for_byte_as_it_was() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    let files = || -> Vec<_> {
        let mut all: Vec<_> = std::fs::read_dir(&p.data).expect("folder").map(|f| f.expect("file").path()).collect();
        all.sort();
        all.into_iter().filter(|f| f.is_file()).map(|f| (f.clone(), std::fs::read(f).expect("file"))).collect()
    };
    let before = files();
    assert!(before.iter().any(|(_, bytes)| bytes.len() > 4096));
    for more in [text("hello"), text(&code()[1..]), json!({"type": "installationUpdate", "action": "remove"}),
        json!({"type": "installationUpdate", "action": "add"})] {
        take(&s, call(1, 1, more));
    }
    assert_eq!(take(&s, call(1, 2, text("hello"))), (0, 1));
    assert!(before == files());
}

#[tokio::test]
async fn nothing_of_a_redemption_leaves_before_the_person_is_known() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    take(&s, call(1, 1, text(&code())));
    assert_eq!(take(&s, call(1, 2, text("first words"))), (1, 0));
    assert!(s.due(21, "").expect("due").redemptions.is_empty());
    s.check_records().expect("valid");
    drop(s);
    let s = p.open();
    let open = s.unchecked(UNTIL - 1).expect("open");
    assert!(open.len() == 1 && open[0].place.conversation.expose() == "a:1" && open[0].place.service.expose() == URL);
    let (context, op) = (open[0].context.expose(), &open[0].op);
    assert!(!s.checked(context, "other", None, 0).expect("another"));
    assert!(s.checked(context, op, colleague(), 0).expect("checked"));
    assert!(s.unchecked(UNTIL - 1).expect("none").is_empty() && !s.checked(context, op, None, 0).expect("once"));
    assert_eq!(s.due(21, "").expect("due").redemptions.len(), 1);
    s.redemption_answer(context, op, A::Admitted { generation: 1 }).expect("admitted");
    let due = s.due(21, "").expect("due");
    let c = &due.contacts[0];
    assert_eq!((c.name.expose(), c.username.as_ref().map(Private::expose)), ("Ada E.", Some("ada@example.org")));
    assert_eq!(due.events[0].text.as_ref().map(Private::expose), Some("first words"));
    assert!(s.place_of(&c.customer).expect("place").is_some_and(|p| p.conversation.expose() == "a:1"));
    // a chat that was made anew
    take(&s, call(1, 3, json!({"text": "x", "conversation": {"conversationType": "personal", "id": "a:new"}})));
    assert!(s.place_of(&c.customer).expect("place").is_some_and(|p| p.conversation.expose() == "a:new"));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_guest_is_gone_and_the_code_stays_good() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    take(&s, call(1, 1, text(&code())));
    take(&s, call(1, 2, text("words")));
    let guest = s.unchecked(0).expect("open").remove(0);
    assert!(s.checked(guest.context.expose(), &guest.op, None, 0).expect("refused"));
    assert!(raw_get(&s, Table::Pending).is_empty() && raw_get(&s, Table::People).is_empty() && raw_get(&s, Table::Events).is_empty());
    take(&s, call(2, 3, text(&code())));
    let own = s.unchecked(0).expect("open").remove(0);
    assert!(s.checked(own.context.expose(), &own.op, colleague(), 0).expect("checked"));
    assert_eq!(s.due(21, "").expect("due").redemptions.len(), 1);
    // the same person again after a refusal
    take(&s, call(1, 4, text(&code())));
    assert_eq!(s.unchecked(0).expect("open").len(), 1);
    s.check_records().expect("valid");
}

#[tokio::test]
async fn who_was_never_checked_goes_with_the_invitation() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    take(&s, call(1, 1, text(&code())));
    assert_eq!(s.unchecked(UNTIL - 1).expect("open").len(), 1);
    assert!(s.unchecked(UNTIL).expect("over").is_empty() && raw_get(&s, Table::Pending).is_empty());
}

#[tokio::test]
async fn a_repeated_call_is_one_event_and_two_people_share_no_number() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    for who in [1, 2] {
        take(&s, call(who, 1, text(&code())));
    }
    let open = s.unchecked(0).expect("open");
    assert_eq!(open.len(), 2);
    for o in &open {
        s.checked(o.context.expose(), &o.op, colleague(), 0).expect("checked");
        s.redemption_answer(o.context.expose(), &o.op, A::Admitted { generation: 1 }).expect("admitted");
    }
    for who in [1, 2, 1, 2] {
        take(&s, call(who, 5, text("same second")));
    }
    assert_eq!(s.due(21, "").expect("due").events.len(), 2);
    assert_eq!(raw_get(&s, Table::Events).len(), 2);
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_customer_may_write_what_looks_like_a_code() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    take(&s, call(1, 1, text(&code())));
    // sent twice by somebody in a hurry: no message
    take(&s, call(1, 2, text(&code())));
    let open = s.unchecked(0).expect("open").remove(0);
    s.checked(open.context.expose(), &open.op, colleague(), 0).expect("checked");
    s.redemption_answer(open.context.expose(), &open.op, A::Admitted { generation: 1 }).expect("admitted");
    assert!(raw_get(&s, Table::Events).is_empty());
    let sum = "0f".repeat(32);
    take(&s, call(1, 3, text(&sum)));
    assert_eq!(s.due(21, "").expect("due").events[0].text.as_ref().map(Private::expose), Some(&*sum));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn an_answer_after_the_end_of_the_invitation_lets_nobody_in() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    take(&s, call(1, 1, text(&code())));
    let open = s.unchecked(UNTIL - 1).expect("open").remove(0);
    assert!(!s.checked(open.context.expose(), &open.op, colleague(), UNTIL).expect("late"));
    assert!(s.due(21, "").expect("due").redemptions.is_empty() && raw_get(&s, Table::Pending).is_empty());
}

#[tokio::test]
async fn a_code_is_taken_though_an_ended_one_still_waits() {
    let later = json!("2023-12-01T00:00:00Z");
    // the DAO's list names the second invitation before the code comes, or after it
    for listed in [true, false] {
        let p = Place::new();
        let (s, d) = found(&p).await;
        take(&s, call(1, 1, text(&code())));
        let second = "cd".repeat(32);
        d.invite(BOT, "00000000000000c5", &Private::new(second.clone()), UNTIL * 2);
        let row = d.bots().await.expect("bots").bots.pop().expect("bot");
        let step = call(1, 2, json!({"text": second, "timestamp": later}));
        if listed {
            s.set_bridge(RID, row).expect("row");
            take(&s, step);
        } else {
            take(&s, step);
            s.set_bridge_after(RID, row, u64::MAX).expect("row");
        }
        assert_eq!(s.unchecked(UNTIL + 1).expect("open").len(), 1, "{listed}");
    }
}

#[tokio::test]
async fn whom_the_dao_already_let_in_loses_no_message() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    take(&s, call(1, 1, text(&code())));
    let open = s.unchecked(0).expect("open").remove(0);
    s.checked(open.context.expose(), &open.op, colleague(), 0).expect("checked");
    take(&s, call(1, 2, text("before")));
    let cid = b::context_id(&[3; 32], "teams", ACCOUNT, open.context.expose());
    let customer = b::customer_id(BOT, &cid);
    // the list says it, the answer to the code never came
    let row = b::CustomerRow {
        customer: customer.clone(), context_id: Some(cid), context: None, generation: 1, state: b::CustomerState::Active, held_until: None,
    };
    assert_eq!(s.take_customers(&[row]).expect("listed"), 0);
    for n in 3..18 {
        take(&s, call(1, n, text("after")));
    }
    let due = s.due(21, "").expect("due");
    assert_eq!((raw_get(&s, Table::Events).len(), due.dropped), (16, 0));
    assert_eq!(due.events[0].text.as_ref().map(Private::expose), Some("before"));
    assert!(raw_get(&s, Table::Pending).is_empty() && s.place_of(&customer).expect("place").is_some());
    assert_eq!(due.contacts[0].username.as_ref().map(Private::expose), Some("ada@example.org"));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn nothing_kept_names_a_refused_guest() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    take(&s, call(1, 1, text(&code())));
    let guest = s.unchecked(0).expect("open").remove(0);
    s.checked(guest.context.expose(), &guest.op, None, 0).expect("refused");
    let kept = serde_json::to_string(&s.bridge().expect("bridge")).expect("text");
    assert!(!kept.contains("99999999-8888"), "{kept}");
}
