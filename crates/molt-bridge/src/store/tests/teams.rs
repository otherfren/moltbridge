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
const TENANT: &str = "11111111-2222-4333-8444-555555555555";
const UNTIL: u64 = 4_000_000_000;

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
    let other = crate::store::mode::Unchecked { known: false, context: open[0].context.clone(), op: "other".into(), place: open[0].place.clone() };
    assert!(!s.checked(&other, None, 0).expect("another"));
    assert!(s.checked(&open[0], colleague(), 0).expect("checked"));
    assert!(s.unchecked(UNTIL - 1).expect("none").is_empty() && !s.checked(&open[0], None, 0).expect("once"));
    assert_eq!(s.due(21, "").expect("due").redemptions.len(), 1);
    s.redemption_answer(context, op, A::Admitted { generation: 1 }).expect("admitted");
    let due = s.due(21, "").expect("due");
    let c = &due.contacts[0];
    assert_eq!((c.name.expose(), c.username.as_ref().map(Private::expose)), ("Ada E.", Some("ada@example.org")));
    assert_eq!(due.events[0].text.as_ref().map(Private::expose), Some("first words"));
    assert!(s.place_of(&c.customer).expect("place").is_some_and(|p| p.conversation.expose() == "a:1"));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_guest_is_gone_and_the_code_stays_good() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    take(&s, call(1, 1, text(&code())));
    take(&s, call(1, 2, text("words")));
    let guest = s.unchecked(0).expect("open").remove(0);
    assert!(s.checked(&guest, None, 0).expect("refused"));
    assert!(raw_get(&s, Table::Pending).is_empty() && raw_get(&s, Table::People).is_empty() && raw_get(&s, Table::Events).is_empty());
    take(&s, call(2, 3, text(&code())));
    let own = s.unchecked(0).expect("open").remove(0);
    assert!(s.checked(&own, colleague(), 0).expect("checked"));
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
        s.checked(o, colleague(), 0).expect("checked");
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
    s.checked(&open, colleague(), 0).expect("checked");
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
    assert!(!s.checked(&open, colleague(), UNTIL).expect("late"));
    assert!(s.due(21, "").expect("due").redemptions.is_empty() && raw_get(&s, Table::Pending).is_empty());
}

async fn row(d: &FakeDao) -> b::BotRow {
    d.bots().await.expect("bots").bots.pop().expect("bot")
}

#[tokio::test]
async fn a_code_is_taken_though_an_ended_one_still_waits() {
    // over by the clock, though the calls name earlier times. The list names the second invitation before its code comes, or after
    let ended = 1_700_000_000;
    for listed in [true, false] {
        let p = Place::new();
        let (s, d) = found(&p).await;
        let (first, second) = ("cd".repeat(32), "ef".repeat(32));
        d.invite(BOT, "00000000000000c5", &Private::new(first.clone()), ended);
        s.set_bridge(RID, row(&d).await).expect("row");
        take(&s, call(1, 1, text(&first)));
        d.invite(BOT, "00000000000000c6", &Private::new(second.clone()), UNTIL);
        if listed { s.set_bridge(RID, row(&d).await).expect("row"); }
        take(&s, call(1, 2, text(&second)));
        if !listed { s.set_bridge_after(RID, row(&d).await, u64::MAX).expect("row"); }
        assert_eq!(s.unchecked(ended + 1).expect("open").len(), 1, "{listed}");
    }
}

#[tokio::test]
async fn whom_the_dao_already_let_in_loses_no_message() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    take(&s, call(1, 1, text(&code())));
    let open = s.unchecked(0).expect("open").remove(0);
    s.checked(&open, colleague(), 0).expect("checked");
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
    s.checked(&guest, None, 0).expect("refused");
    let kept = serde_json::to_string(&s.bridge().expect("bridge")).expect("text");
    assert!(!kept.contains("99999999-8888"), "{kept}");
}

/// Person 1 as a customer whose chat `a:1` was checked: the context and the customer id.
fn admitted(s: &Store) -> (String, String) {
    take(s, call(1, 1, text(&code())));
    let open = s.unchecked(0).expect("open").remove(0);
    let context = open.context.expose().to_owned();
    s.checked(&open, colleague(), 0).expect("checked");
    s.redemption_answer(&context, &open.op, A::Admitted { generation: 1 }).expect("admitted");
    let customer = b::customer_id(BOT, &b::context_id(&[3; 32], "teams", ACCOUNT, &context));
    (context, customer)
}

fn chat(s: &Store, customer: &str) -> String {
    s.place_of(customer).expect("store").map(|p| p.conversation.expose().to_owned()).unwrap_or_default()
}

/// From another conversation than before.
fn moved(n: u64, more: Value) -> b::Inbound {
    let mut all = json!({"conversation": {"conversationType": "personal", "id": "a:new"}});
    all.as_object_mut().expect("object").extend(more.as_object().expect("object").clone());
    call(1, n, all)
}

const AT: u64 = 1_672_531_200;

#[tokio::test]
async fn another_chat_of_a_customer_counts_once_it_is_checked() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    let (context, customer) = admitted(&s);
    assert!(!s.chat_in_check(&context).expect("store"));
    take(&s, moved(2, text("from the new one")));
    take(&s, moved(3, json!({"type": "installationUpdate", "action": "remove"})));
    take(&s, call(1, 4, text("from the old one")));
    assert_eq!((chat(&s, &customer).as_str(), raw_get(&s, Table::Events).len()), ("a:1", 1));
    assert!(s.chat_in_check(&context).expect("store") && s.due(21, "").expect("due").contacts[0].reachable);
    s.check_records().expect("valid");
    let open = s.unchecked(AT).expect("open");
    assert!(open.len() == 1 && open[0].known && open[0].place.conversation.expose() == "a:new");
    assert!(s.checked(&open[0], colleague(), AT).expect("checked"));
    assert_eq!((chat(&s, &customer).as_str(), raw_get(&s, Table::Events).len()), ("a:new", 2));
    assert!(!s.chat_in_check(&context).expect("store") && !s.due(21, "").expect("due").contacts[0].reachable);
    assert!(s.unchecked(AT).expect("none").is_empty());
    s.check_records().expect("valid");
}

#[tokio::test]
async fn another_chat_that_is_not_the_customers_changes_nothing() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    let (context, customer) = admitted(&s);
    for (n, end) in [(2, false), (3, true)] {
        take(&s, moved(n, text("words")));
        let open = s.unchecked(AT).expect("open").remove(0);
        if end {
            // nobody could say for a day, and then it is too late
            let late = crate::store::unix_now() as u64 + 86_401;
            assert!(!s.checked(&open, colleague(), late).expect("late"));
            assert_eq!(s.unchecked(crate::store::unix_now() as u64 + 86_401).expect("over").len(), 0);
        } else {
            assert!(s.checked(&open, None, AT).expect("refused"));
        }
        assert!(!s.chat_in_check(&context).expect("store"));
        assert_eq!((chat(&s, &customer).as_str(), s.due(21, "").expect("due").dropped), ("a:1", n - 1));
    }
    assert!(raw_get(&s, Table::Events).is_empty());
    // no more chats than a few wait, and what is left out is counted
    for n in 4..10 {
        take(&s, call(1, n, json!({"text": "x", "conversation": {"conversationType": "personal", "id": format!("a:x{n}")}})));
    }
    assert_eq!((s.unchecked(AT).expect("open").len(), s.due(21, "").expect("due").dropped), (3, 5));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_customer_of_the_list_is_checked_with_the_first_message() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    let step = call(1, 2, text("hello"));
    let cid = b::context_id(&[3; 32], "teams", ACCOUNT, step.context.expose());
    let customer = b::customer_id(BOT, &cid);
    let row = |state| b::CustomerRow {
        customer: customer.clone(), context_id: Some(cid.clone()), context: None, generation: 1, state, held_until: None,
    };
    assert_eq!(s.take_customers(&[row(b::CustomerState::Active)]).expect("listed"), 0);
    take(&s, step);
    assert!(raw_get(&s, Table::Events).is_empty() && s.unchecked(AT).expect("open").len() == 1);
    // in a state this version does not know, or blocked: nothing waits any more
    for state in [b::CustomerState::Unknown, b::CustomerState::Active, b::CustomerState::Blocked, b::CustomerState::Ended] {
        assert_eq!(s.take_customers(&[row(state)]).expect("listed"), 0);
        assert!(s.unchecked(AT).expect("open").is_empty());
        s.check_records().expect("valid");
        if state == b::CustomerState::Active { take(&s, call(1, 3, text("again"))); }
    }
    assert_eq!(s.due(21, "").expect("due").dropped, 2);
}

#[tokio::test]
async fn a_customer_of_the_list_gets_a_contact_with_the_check() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    let step = call(1, 2, json!({"type": "installationUpdate", "action": "remove"}));
    let cid = b::context_id(&[3; 32], "teams", ACCOUNT, step.context.expose());
    assert_eq!(s.take_customers(&[b::CustomerRow {
        customer: b::customer_id(BOT, &cid), context_id: Some(cid), context: None, generation: 1, state: b::CustomerState::Active, held_until: None,
    }]).expect("listed"), 0);
    take(&s, step);
    let open = s.unchecked(AT).expect("open").remove(0);
    s.checked(&open, colleague(), AT).expect("checked");
    let c = s.due(21, "").expect("due").contacts.remove(0);
    assert_eq!((c.name.expose(), c.username.as_ref().map(Private::expose), c.reachable), ("Ada E.", Some("ada@example.org"), false));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn while_a_code_waits_only_the_code_moves_the_chat_and_losses_are_counted() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    take(&s, call(1, 1, text(&code())));
    take(&s, moved(2, text("not taken")));
    take(&s, call(1, 20, text("goes with the first chat")));
    let at = |s: &Store| s.unchecked(0).expect("open").remove(0);
    let before = at(&s);
    assert_eq!(at(&s).place.conversation.expose(), "a:1");
    take(&s, moved(3, text(&code())));
    let open = at(&s);
    assert_eq!(open.place.conversation.expose(), "a:new");
    // the answer about the first chat says nothing of the second
    assert!(!s.checked(&before, colleague(), 0).expect("store"));
    s.check_records().expect("valid");
    for n in 4..16 {
        take(&s, moved(n, text("words")));
    }
    s.checked(&open, colleague(), 0).expect("checked");
    s.redemption_answer(open.context.expose(), &open.op, A::Admitted { generation: 1 }).expect("admitted");
    assert_eq!((raw_get(&s, Table::Events).len(), s.due(21, "").expect("due").dropped), (10, 4));
}

/// The same step, with an answer about another chat.
fn elsewhere(u: &crate::store::mode::Unchecked) -> crate::store::mode::Unchecked {
    let place = b::Place { conversation: Private::new("a:asked"), ..u.place.clone() };
    crate::store::mode::Unchecked { known: u.known, context: u.context.clone(), op: u.op.clone(), place }
}

/// From the chat `id`, all with the same message number.
fn same_number(id: &str, second: u8, words: &str) -> b::Inbound {
    let place = json!({"conversationType": "personal", "id": id});
    call(1, 5, json!({"text": words, "timestamp": format!("2023-01-01T00:01:{second:02}Z"), "conversation": place}))
}

#[tokio::test]
async fn an_answer_about_one_chat_moves_nobody_to_another_with_the_same_number() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    let customer = known(&s);
    take(&s, same_number("a:false", 1, "words"));
    take(&s, same_number("a:1", 2, "words"));
    let own = s.unchecked(AT).expect("open").into_iter().find(|u| u.place.conversation.expose() == "a:1").expect("asked");
    assert!(!s.checked(&elsewhere(&own), colleague(), AT).expect("store"));
    assert!(s.checked(&own, colleague(), AT).expect("checked"));
    assert_eq!(chat(&s, &customer), "a:1");
}

#[tokio::test]
async fn a_code_from_another_chat_with_the_same_number_needs_its_own_answer() {
    let p = Place::new();
    let (s, _) = found(&p).await;
    take(&s, same_number("a:1", 1, &code()));
    let asked = s.unchecked(0).expect("open").remove(0);
    assert!(!s.checked(&elsewhere(&asked), colleague(), 0).expect("store"));
    take(&s, same_number("a:false", 2, &code()));
    assert!(!s.checked(&asked, colleague(), 0).expect("store"));
    assert_eq!(s.unchecked(0).expect("open").len(), 1);
}

/// Person 1 as a customer of the DAO's list, whose chat nobody knows yet.
fn known(s: &Store) -> String {
    let cid = b::context_id(&[3; 32], "teams", ACCOUNT, call(1, 1, text("x")).context.expose());
    let customer = b::customer_id(BOT, &cid);
    assert_eq!(s.take_customers(&[b::CustomerRow {
        customer: customer.clone(), context_id: Some(cid), context: None, generation: 1, state: b::CustomerState::Active, held_until: None,
    }]).expect("listed"), 0);
    customer
}

fn reachable(s: &Store) -> bool {
    s.due(21, "").expect("due").contacts[0].reachable
}

#[tokio::test]
async fn who_writes_after_the_app_was_removed_can_be_written_to() {
    let removed = |more: Value| {
        let mut all = json!({"type": "installationUpdate", "action": "remove"});
        all.as_object_mut().expect("object").extend(more.as_object().expect("object").clone());
        all
    };
    let p = Place::new();
    let (s, _) = found(&p).await;
    admitted(&s);
    take(&s, call(1, 10, removed(json!({}))));
    // written before, or no message of now
    take(&s, call(1, 9, text("late on its way")));
    take(&s, call(1, 11, json!({"type": "messageDelete", "channelData": {"eventType": "softDeleteMessage", "tenant": {"id": TENANT}}})));
    assert!(!reachable(&s));
    take(&s, call(1, 12, text("back again")));
    assert!(reachable(&s));
    s.check_records().expect("valid");
    // a removal that names a time to come holds nobody back for longer
    take(&s, call(1, 13, removed(json!({"timestamp": "2999-01-01T00:00:00Z"}))));
    assert!(!reachable(&s));
    let year = 4_000_000_000_000u64;
    take(&s, call(1, 14, json!({"text": "now", "id": year.to_string(), "timestamp": "2998-01-01T00:00:00Z"})));
    assert!(!reachable(&s), "both count as now");
    // back in a new chat
    let p = Place::new();
    let (s, _) = found(&p).await;
    admitted(&s);
    take(&s, call(1, 10, removed(json!({}))));
    for (n, after) in [(9, false), (11, true)] {
        take(&s, moved(n, text("from the new chat")));
        let open = s.unchecked(AT).expect("open").remove(0);
        assert!(s.checked(&open, colleague(), AT).expect("checked"));
        assert_eq!(reachable(&s), after, "{n}");
        // back to the old one
        if !after {
            take(&s, call(1, 8, text("old")));
            let open = s.unchecked(AT).expect("open").remove(0);
            assert!(s.checked(&open, colleague(), AT).expect("checked"));
        }
    }
    s.check_records().expect("valid");
}
