use super::*;

#[test]
fn a_claim_blocks_the_next_one_until_it_is_dropped() {
    let sole = SoleInstance::default();
    let claim = sole.try_claim().expect("nothing is open");
    assert!(sole.try_claim().is_none());
    drop(claim);
    assert!(sole.try_claim().is_some());
}

#[test]
fn a_parked_claim_stays_taken_until_its_entry_leaves() {
    let sole = SoleInstance::default();
    sole.park(sole.try_claim().expect("nothing is open"));
    assert!(sole.try_claim().is_none(), "the idle instance is open");
    drop(sole.unpark());
    assert!(sole.try_claim().is_some());
}

/// The middle registration never needs the token, and still hands it on.
#[test]
fn a_replacement_of_a_replacement_shares_the_token() {
    let (first, second, third) = (
        SoleInstance::default(),
        SoleInstance::default(),
        SoleInstance::default(),
    );
    second.inherit_from(&first);
    let claim = first.try_claim().expect("nothing is open");
    third.inherit_from(&second);
    assert!(third.try_claim().is_none());
    drop(claim);
    assert!(third.try_claim().is_some());
}

#[tokio::test]
async fn a_waiting_create_continues_when_the_instance_is_gone() {
    let sole = Arc::new(SoleInstance::default());
    let claim = sole.claim().await;
    let waiting = {
        let sole = Arc::clone(&sole);
        tokio::spawn(async move { sole.claim().await })
    };
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished());
    drop(claim);
    let claim = waiting.await.expect("task");
    assert!(sole.try_claim().is_none());
    drop(claim);
}
