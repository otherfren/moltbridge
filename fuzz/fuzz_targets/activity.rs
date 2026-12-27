#![no_main]
//! What Microsoft sends, as a step: whatever comes, a step is one the DAO's contract takes.
use libfuzzer_sys::fuzz_target;
use molt_bridge::bridge::{InboundOp, KINDS, OTHER_KINDS};
use molt_bridge::teams::{member, read, service, Own, Read};

const ACCOUNT: &str = "11111111-2222-4333-8444-555555555555/aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const URL: &str = "https://smba.trafficmanager.net/amer/";

fuzz_target!(|data: &[u8]| {
    let own = Own::of(ACCOUNT).expect("account");
    let _ = member(data, "99999999-8888-4777-8666-555555555555", &own);
    if let Some(path) = std::str::from_utf8(data).ok().and_then(service) {
        assert!(!path.contains(['@', ':', '\\', '?', '#', '%']));
    }
    if let Read::Step(step) = read(data, URL, &own) {
        // a code comes as a message too
        let code = matches!(step.ops.last(), Some(InboundOp::Redeem { .. }));
        assert!(step.context.expose().len() == 73 && step.id.len() == 64 && step.ops.len() == 2 + usize::from(code));
        for op in &step.ops {
            let InboundOp::Message(m) = op else { continue };
            assert!(m.text.is_some() || m.omitted.is_some());
            assert!(m.text.as_ref().is_none_or(|t| (1..=65_536).contains(&t.expose().len())));
            assert!(m.omitted.as_deref().is_none_or(|w| KINDS.contains(&w) || OTHER_KINDS.contains(&w)));
            assert_eq!(m.edits.is_some(), m.event.starts_with("e:"));
        }
    }
});
