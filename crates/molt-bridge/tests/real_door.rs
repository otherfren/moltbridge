//! The sixteen ignored tests use real moltd nodes. See docs/archive/development.md for programs and commands.

mod authority;
#[path = "real_door/bridge.rs"]
mod bridge;
#[path = "real_door/contract.rs"]
mod contract;
#[path = "real_door/door.rs"]
mod door;
#[path = "real_door/email.rs"]
mod email;
#[path = "real_door/lab.rs"]
mod lab;
#[path = "real_door/members.rs"]
mod members;
#[path = "real_door/model.rs"]
mod model;
#[path = "real_door/teams.rs"]
mod teams;
#[path = "real_door/two.rs"]
mod two;
#[path = "real_door/whole.rs"]
mod whole;
#[path = "real_door/wire.rs"]
mod wire;

use contract::Contract;
use door::Door;
use lab::{Checker, Lab};

/// What the real door said when this was last recorded.
const FAST: &str = include_str!("real_door/said.txt");
const SLOW: &str = include_str!("real_door/said_slow.txt");

fn differences(want: &str, got: &[String]) -> String {
    let want: Vec<&str> = want.lines().collect();
    let longest = want.len().max(got.len());
    let line = |i: usize| (want.get(i).copied().unwrap_or("nothing"), got.get(i).map_or("nothing", String::as_str));
    let differ: Vec<String> =
        (0..longest).map(line).filter(|(w, g)| w != g).map(|(w, g)| format!("recorded {w}\nnow      {g}\n")).collect();
    differ.join("\n")
}

fn check(what: &str, want: &str, got: &[String]) {
    let differ = differences(want, got);
    assert!(differ.is_empty(), "{what}:\n{differ}");
}

/// `RECORD=1` replaces what was recorded.
fn check_real(file: &str, want: &str, got: &[String]) {
    eprintln!("{} replies", got.iter().filter(|l| !l.starts_with("---")).count());
    if std::env::var_os("RECORD").is_some() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/real_door").join(file);
        std::fs::write(path, got.join("\n") + "\n").expect("record");
    } else {
        check("the real door", want, got);
    }
}

#[tokio::test]
async fn the_fake_door_says_what_the_real_one_said() {
    let mut c = Contract::new(Door::fake().await);
    c.all().await;
    check("the fake door", FAST, &c.lines);
}

#[tokio::test]
async fn the_fake_door_is_alone_and_forgets_like_the_real_one() {
    let mut c = Contract::new(Door::fake().await);
    c.slow().await;
    check("the fake door", SLOW, &c.lines);
}

#[test]
fn without_the_programs_the_real_door_fails() {
    let mut c = std::process::Command::new(std::env::current_exe().expect("exe"));
    let out = c.arg("--ignored").env_remove("MOLTD").env_remove("DEV_RELAY").env_remove("MOLT_CHECK").env_remove("RECORD").output().expect("run");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success() && said.contains(" 0 passed; 16 failed;"), "{said}");
}

async fn real() -> Contract {
    let start = std::time::Instant::now();
    let lab = Lab::found(&["anna", "ben"], Checker::Optional).await;
    eprintln!("founded after {} s", start.elapsed().as_secs());
    Contract::new(Door::real(lab).await)
}

#[tokio::test]
#[ignore = "needs moltd and dev_relay, six minutes"]
async fn the_real_door_says_what_was_recorded() {
    let mut c = real().await;
    c.all().await;
    check_real("said.txt", FAST, &c.lines);
}

#[tokio::test]
#[ignore = "needs moltd and dev_relay, eighty minutes"]
async fn the_real_door_alone_and_after_the_retention() {
    let mut c = real().await;
    c.slow().await;
    check_real("said_slow.txt", SLOW, &c.lines);
}

#[tokio::test]
#[ignore = "needs moltd and dev_relay, an hour"]
async fn a_bridge_lives_with_a_real_dao() {
    let mut w = whole::Whole::begin(Lab::found(&["anna", "ben", "cora"], Checker::Optional).await).await;
    let start = std::time::Instant::now();
    let at = |what: &str| eprintln!("[{:>5} s] {what}", start.elapsed().as_secs());
    at("talk");
    w.talk().await;
    at("doubt");
    w.doubt().await;
    at("kills");
    w.kills().await;
    at("storm");
    w.storm().await;
    at("restarts");
    w.restarts().await;
    at("renewal");
    w.renewal().await;
    at("pause");
    w.pause().await;
    at("a seat away");
    w.away().await;
    at("end");
    w.end().await;
}

#[tokio::test]
#[ignore = "needs moltd and dev_relay, a quarter of an hour"]
async fn a_teams_bot_lives_with_a_real_dao() {
    teams::Teams::begin(Lab::found(&["anna", "ben", "cora"], Checker::Optional).await).await.live().await;
}

#[tokio::test]
#[ignore = "needs moltd and dev_relay, four minutes"]
async fn an_email_bot_lives_with_a_real_dao() {
    email::Mail::begin(Lab::found(&["anna", "ben", "cora"], Checker::Optional).await).await.live().await;
}

#[tokio::test]
#[ignore = "needs moltd v0.2.3 or newer and dev_relay, seven minutes"]
async fn a_telegram_and_an_email_bot_of_one_dao_stay_apart() {
    two::telegram_and_email(Lab::found(&["anna", "ben", "cora"], Checker::Optional).await).await;
}

#[tokio::test]
#[ignore = "needs moltd v0.2.3 or newer and dev_relay, nine minutes"]
async fn two_telegram_bots_of_one_dao_stay_apart() {
    two::two_telegrams(Lab::found(&["anna", "ben", "cora"], Checker::Optional).await).await;
}

#[tokio::test]
#[ignore = "needs moltd newer than v0.2.2 and dev_relay, five minutes"]
async fn colleagues_of_a_voted_list_need_no_code() {
    teams::Teams::begin(Lab::found(&["anna", "ben", "cora"], Checker::Optional).await).await.listed().await;
}

#[tokio::test]
#[ignore = "needs moltd v0.2.3 or newer and dev_relay, eight minutes"]
async fn a_bot_moves_into_the_daos_care() {
    movable().await.moves().await;
}

#[tokio::test]
#[ignore = "needs moltd v0.2.3 or newer and dev_relay, ten minutes"]
async fn a_move_survives_a_kill_at_each_step() {
    movable().await.moves_through_kills().await;
}

#[tokio::test]
#[ignore = "needs moltd v0.2.3 or newer and dev_relay, eight minutes"]
async fn a_move_goes_back_with_the_backup() {
    movable().await.goes_back().await;
}

async fn movable() -> whole::Whole {
    let lab = Lab::found(&["anna", "ben", "cora"], Checker::Optional).await;
    for seat in 0..3 {
        // the texts are read here as the members do, not as an agent
        lab.insist(seat, "patch_settings", serde_json::json!({"consulate_check": false})).await;
    }
    whole::Whole::begin(lab).await
}

async fn checked(set_up: bool) -> whole::Whole {
    whole::Whole::begin(Lab::found(&["anna", "ben", "cora"], Checker::Required { set_up }).await).await
}

#[tokio::test]
#[ignore = "needs moltd, dev_relay and molt-check.py, a quarter of an hour"]
async fn no_agent_reads_a_customer_before_the_check() {
    checked(false).await.withheld().await;
}

#[tokio::test]
#[ignore = "needs moltd, dev_relay and molt-check.py, two hours"]
async fn a_model_that_is_down_lets_nothing_through() {
    checked(true).await.without_a_model().await;
}

#[tokio::test]
#[ignore = "needs moltd, dev_relay and molt-check.py, half an hour"]
async fn a_verdict_outlives_a_killed_node() {
    checked(true).await.killed_checks().await;
}

#[tokio::test]
#[ignore = "needs moltd, dev_relay and molt-check.py, a quarter of an hour"]
async fn many_texts_of_another_client_do_not_crowd_out_customers() {
    checked(true).await.beside_another().await;
}

#[tokio::test]
#[ignore = "needs moltd, dev_relay and molt-check.py, a quarter of an hour"]
async fn the_bridge_says_how_a_real_node_checks() {
    checked(false).await.reported().await;
}
