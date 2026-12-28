//! What the journal leaves in the ledger beside the digest: the effect of a
//! fresh slot described, and its request, sealed, until the answer is known.

use nebula_credential::SecretString;
use nebula_resource::ResourceConfig as _;

use super::*;

/// The effect recorded at the `index`th slot of the node.
async fn effect_at(harness: &Harness, index: usize) -> DescribedEffect {
    let slot = harness.slots().await[index].record().operation().slot_id();
    harness
        .ledger
        .read_effect(&harness.scope, slot)
        .await
        .expect("the slot reads back")
        .expect("the journal describes every fresh slot")
}

/// The request kept at the `index`th slot, opened as another process would:
/// from what the ledger answers and the same keys.
async fn opened_at(harness: &Harness, index: usize) -> Option<SecretBytes> {
    let effect = effect_at(harness, index).await;
    let slots = harness.slots().await;
    let execution = harness.execution_id.to_string();
    let occurrence = EffectOccurrenceKey::new(
        &harness.scope,
        &execution,
        "charge",
        slots[index].occurrence(),
    );
    let address = RequestAddress::new(occurrence, effect.description());
    effect.open_request().map(|sealed| {
        harness
            .vault
            .open(&address, sealed)
            .expect("the request opens at its own slot")
    })
}

#[tokio::test]
async fn a_write_without_an_answer_keeps_its_request_and_an_answer_erases_it() {
    let harness = Harness::new().await;
    harness.desk.script(&[Reply::Applied, Reply::Lost]);
    let journal = harness.journal(1);
    let gateway = harness.handle(&journal);
    gateway
        .submit(Charge::<false> { order: 7 })
        .await
        .expect("applied");
    gateway
        .submit(Charge::<false> { order: 8 })
        .await
        .expect_err("the answer was lost");
    assert!(journal.conclude(DRAIN).await.is_err(), "outcome unknown");

    for index in 0..2 {
        let effect = effect_at(&harness, index).await;
        let description = effect.description();
        assert_eq!(description.operation(), "billing.charge");
        assert_eq!(description.version(), 1);
        assert_eq!(description.place().resource(), "billing.gateway");
        assert!(description.place().credentials().is_empty());
        assert_eq!(
            description.place().config_fingerprint(),
            GatewayConfig { endpoint: 1 }.fingerprint()
        );
    }
    assert_eq!(opened_at(&harness, 0).await, None, "answered: erased");
    assert_eq!(
        opened_at(&harness, 1).await.expect("kept").as_ref(),
        br#"{"order":8}"#,
        "unknown: what was asked is still there, byte for byte"
    );
}

/// Another account of the same provider is another place.
#[tokio::test]
async fn the_place_names_the_credentials_of_the_row() {
    let harness = Harness::new().await;
    let identity = SlotIdentity::from_row_bindings(Some("res_1"), [("key", "cred_1")]);
    harness
        .manager
        .register(RegistrationSpec {
            resource: Gateway(Arc::clone(&harness.desk)),
            config: GatewayConfig { endpoint: 2 },
            scope: nebula_core::ScopeLevel::Global,
            slot_identity: identity.clone(),
            topology: Resident::<Gateway>::new(ResidentConfig::default()),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register the bound row");
    harness.desk.script(&[Reply::Lost]);
    let journal = harness.journal(1);
    Harness::handle_at(&harness.manager, &journal, &identity)
        .submit(Charge::<false> { order: 7 })
        .await
        .expect_err("the answer was lost");

    let effect = effect_at(&harness, 0).await;
    let place = effect.description().place();
    assert_eq!(
        place.credentials(),
        [
            ("@row".to_owned(), "res_1".to_owned()),
            ("key".to_owned(), "cred_1".to_owned()),
        ]
    );
    assert_eq!(
        place.config_fingerprint(),
        GatewayConfig { endpoint: 2 }.fingerprint()
    );
    assert!(opened_at(&harness, 0).await.is_some());
}

/// A `Write` that carries a secret.
#[derive(Serialize, Deserialize)]
struct SetPin {
    pin: SecretString,
}

impl Operation<Gateway> for SetPin {
    type Output = u64;
    const KEY: &'static str = "billing.set_pin";

    async fn run(self, cx: &mut OperationCx<'_, Gateway>) -> Result<u64, OperationError> {
        cx.call(Cost::ONE, async move |desk, ()| desk.charge(None).await)
            .await
    }
}

#[tokio::test]
async fn a_secret_and_a_recorded_read_are_described_and_never_kept() {
    let harness = Harness::new().await;
    harness.desk.script(&[Reply::Lost, Reply::Lost]);
    let journal = harness.journal(1);
    let gateway = harness.handle(&journal);
    gateway
        .submit(Ask::new())
        .await
        .expect_err("the answer was lost");
    gateway
        .submit(SetPin {
            pin: SecretString::new("0000"),
        })
        .await
        .expect_err("the answer was lost");

    for (index, operation) in [(0, "model.ask"), (1, "billing.set_pin")] {
        let effect = effect_at(&harness, index).await;
        assert_eq!(effect.description().operation(), operation);
        assert_eq!(effect.open_request(), None, "{operation}");
    }
}

/// Without its key the vault can keep nothing, so the effect is not begun:
/// nothing is written or sent, and a later turn finds the position free. A
/// recorded slot needs no key to replay.
#[tokio::test]
async fn a_vault_without_its_key_defers_a_fresh_write_and_not_a_replay() {
    let harness = Harness::new().await;
    harness.vault.keyless.store(true, Ordering::SeqCst);
    let first = harness.journal(1);
    let refused = harness
        .handle(&first)
        .submit(Charge::<false> { order: 7 })
        .await
        .expect_err("no key, no prepare");
    assert_eq!(refused.sent(), SentState::NotSent);
    let verdict = first.conclude(DRAIN).await;
    assert_eq!(
        verdict,
        Err(EffectExecutionError::RequestNotSealed(
            RequestVaultError::KeyUnavailable
        ))
    );
    assert!(verdict.is_err_and(EffectExecutionError::is_deferred));
    assert!(harness.desk.keys().is_empty());
    assert!(harness.slots().await.is_empty());

    harness.vault.keyless.store(false, Ordering::SeqCst);
    let second = harness.journal(1);
    let receipt = harness
        .handle(&second)
        .submit(Charge::<false> { order: 7 })
        .await
        .expect("applied");
    assert_eq!(second.conclude(DRAIN).await, Ok(()));

    harness.vault.keyless.store(true, Ordering::SeqCst);
    let retry = harness.journal(2);
    let replayed = harness
        .handle(&retry)
        .submit(Charge::<false> { order: 7 })
        .await
        .expect("replayed");
    assert_eq!(replayed, receipt);
    assert_eq!(retry.conclude(DRAIN).await, Ok(()));
    assert_eq!(harness.desk.keys().len(), 1);
}
