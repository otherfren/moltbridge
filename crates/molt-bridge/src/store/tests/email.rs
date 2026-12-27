use super::*;
use crate::bridge::{self as b, Dao, Signed};
use crate::store::mode::Access;
use crate::testing::dao::FakeDao;

const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BOT: &str = "00000000000000b3";
const API: &str = "mrk_0123456789abcdef_first";
const OFFICE: &str = "office@example.org";

/// A bridge for a bot of `provider`, founded or refused.
async fn found(p: &Place, provider: &str, account: &str) -> (Store, FakeDao, crate::store::Result<()>) {
    let mut s = Store::create(&p.data, &p.key).expect("create");
    s.start_lineage(&Lineage::new().expect("lineage")).expect("start");
    let d = FakeDao::new(RID, API);
    d.bot_of(provider, BOT, account, [3; 32], API, &s.ensure_machine_key().expect("identity").public());
    let row = d.bots().await.expect("bots").bots.pop().expect("bot");
    let done = s.found_bridge(RID, row, Access { key: Private::new(API), credential: Private::new("password") });
    (s, d, done)
}

async fn listed(s: &Store, d: &FakeDao) {
    let rows = d.customers(BOT, "").await.expect("customers").rows;
    assert_eq!(s.take_customers(&rows).expect("page"), 0);
}

fn contacts(s: &Store) -> Vec<b::Contact> {
    s.due(21, "").expect("due").contacts
}

#[tokio::test]
async fn an_email_bot_is_valid() {
    let p = Place::new();
    let (s, _, done) = found(&p, "email", OFFICE).await;
    done.expect("founded");
    s.check_records().expect("valid");
    for account in ["Office@example.org", "office", "42", ""] {
        let done = found(&Place::new(), "email", account).await.2;
        assert!(matches!(done, Err(Error::Illegal("invalid bridge"))), "{account}");
    }
    assert!(found(&Place::new(), "pigeon", "42").await.2.is_err());
}

#[tokio::test]
async fn a_customer_named_by_the_dao_gets_a_contact() {
    let p = Place::new();
    let (s, d, done) = found(&p, "email", OFFICE).await;
    done.expect("founded");
    let anna = d.list(BOT, "anna@example.net");
    listed(&s, &d).await;
    let c = contacts(&s).remove(0);
    assert_eq!((c.customer.as_str(), c.context.expose(), c.name.expose()), (anna.as_str(), "anna@example.net", ""));
    assert!(c.username.is_none() && c.reachable && c.at_ms == 1);
    assert!(c.signed_as("email", RID).is_ok() && c.signed_as("telegram", RID).is_err());
    s.check_records().expect("valid");
    s.contact_answer(&anna, 1, b::ContactResult::Stored).expect("told");
    // the same list again brings nothing new
    listed(&s, &d).await;
    assert!(contacts(&s).is_empty());
    // of an ended customer nothing is told
    d.end(&anna);
    d.advance(600);
    listed(&s, &d).await;
    assert!(contacts(&s).is_empty());
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_first_contact_never_replaces_a_better_one() {
    let p = Place::new();
    let (s, d, done) = found(&p, "email", OFFICE).await;
    done.expect("founded");
    let anna = d.list(BOT, "anna@example.net");
    listed(&s, &d).await;
    // an earlier machine told the DAO more, perhaps that the address is gone
    s.contact_answer(&anna, 1, b::ContactResult::Outdated { at_ms: 7000 }).expect("done");
    listed(&s, &d).await;
    assert!(contacts(&s).is_empty());
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_telegram_customer_without_a_profile_gets_none() {
    let p = Place::new();
    let (s, d, done) = found(&p, "telegram", "42").await;
    done.expect("founded");
    d.list(BOT, "7314159265");
    listed(&s, &d).await;
    assert!(contacts(&s).is_empty());
}

#[tokio::test]
async fn a_signing_key_outlives_the_bots_row_and_is_sealed() {
    let p = Place::new();
    let (mut s, d, done) = found(&p, "email", OFFICE).await;
    done.expect("founded");
    let (one, two) = (Private::new("the first subkey"), Private::new("the second subkey"));
    let key = |k: &Private| crate::store::mode::MailKey { subkey: k.clone(), cert: "public".into() };
    // only a key this store made is taken
    assert!(s.take_mail_key(&key(&one)).is_err());
    s.ask_mail_key(&one).expect("asked");
    s.take_mail_key(&key(&one)).expect("taken");
    s.ask_mail_key(&two).expect("asked again");
    let held = |s: &Store| {
        let (used, asked) = s.mail_keys().expect("keys");
        (used.map(|k| k.subkey.expose().to_owned()), asked.map(|k| k.expose().to_owned()))
    };
    let both = (Some("the first subkey".to_owned()), Some("the second subkey".to_owned()));
    // the next look at the bot writes its row anew
    d.pause(BOT, true);
    s.set_bridge(RID, d.bots().await.expect("bots").bots.pop().expect("bot")).expect("row");
    assert_eq!(held(&s), both);
    drop(s);
    s = p.open();
    assert_eq!(held(&s), both);
    s.check_records().expect("valid");
    let raw = p.raw();
    assert!(!raw.windows(6).any(|w| w == b"subkey"));
    s.take_mail_key(&key(&two)).expect("renewed");
    assert_eq!(held(&s), (Some("the second subkey".into()), None));
}

#[tokio::test]
async fn a_telegram_bot_holds_no_signing_key() {
    let (s, _, done) = found(&Place::new(), "telegram", "42").await;
    done.expect("founded");
    assert!(s.ask_mail_key(&Private::new("subkey")).is_err());
}

#[tokio::test]
async fn a_message_id_is_the_same_on_every_machine_and_another_for_every_mail() {
    let (a, b) = (found(&Place::new(), "email", OFFICE).await.0, found(&Place::new(), "email", OFFICE).await.0);
    let id = |s: &Store, action, part| s.bridge().expect("bridge").message_id(action, part).expect("id");
    let one = id(&a, "a1", 0);
    assert!(one.starts_with('<') && one.ends_with("@example.org>") && one.len() == 32 + "<@example.org>".len());
    assert_eq!(one, id(&b, "a1", 0));
    assert!(one != id(&a, "a2", 0) && one != id(&a, "a1", 1));
}
