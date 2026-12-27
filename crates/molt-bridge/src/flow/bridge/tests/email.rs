//! A bot that only sends, and whose replies go whole.

use super::*;

const OFFICE: &str = "office@example.org";
const ANNA: &str = "anna@example.net";

#[tokio::test]
async fn an_email_contact_is_signed_by_its_own_rules() {
    let w = World::of("email", OFFICE).await;
    let mut r = w.rounds();
    let anna = w.dao.list(BOT, ANNA);
    w.turn(&mut r).await;
    let c = w.dao.contact_of(&anna).expect("contact");
    assert_eq!((c.context.expose(), c.name.expose(), c.at_ms, c.reachable), (ANNA, "", 1, true));
    assert!(!w.dao.broken());
    w.store.check_records().expect("valid");
}
