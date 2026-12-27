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
