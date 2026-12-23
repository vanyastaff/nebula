//! `#[derive(Resource)]` emits `PinSlots` for the managed call facade: a
//! generated `<Name>PinnedSlots` for a credentialed struct (read through
//! `<field>()` accessors, redacted `Debug`), `()` for a slot-less one.
//!
//! This lives outside the crate because the derive's generated paths name
//! `nebula_resource` from a consumer's point of view.

use std::sync::Arc;

use nebula_core::{DeclaresDependencies, scope::Scope};
use nebula_credential::{Component, kind};
use nebula_credential::{
    Credential, CredentialContext, CredentialError, CredentialGuard, Metadata, SecretString,
    SecretToken, StaticResolveResult,
};
use nebula_resource::{
    CredentialSlot, Error, Manager, PinSlots, RegistrationSpec, Resident, ResidentConfig, Resource,
    ResourceConfig, ResourceContext, ScopeLevel, SlotCell, SlotIdentity,
    call::{Cost, Effect, Operation, OperationCx, OperationError},
    resource::Provider,
    topology::ResidentProvider,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

#[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
struct MailerConfig {
    version: u64,
}

impl ResourceConfig for MailerConfig {
    fn fingerprint(&self) -> u64 {
        self.version
    }
}

/// A credentialed resource with a raw guard slot and an optional credential
/// alias slot.
#[derive(Resource)]
struct Mailer {
    #[credential(key = "smtp")]
    smtp: SlotCell<CredentialGuard<ApiToken>>,
    #[credential(key = "api", optional)]
    api: CredentialSlot<ApiToken>,
}

impl Component for Mailer {
    type Kind = kind::Resource;
    type Config = MailerConfig;

    const KEY: &'static str = "derived.mailer";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("Mailer"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Mailer {
    type Instance = ();
    type Topology = Resident<Self>;

    async fn create(&self, _: &MailerConfig, _: &ResourceContext) -> Result<(), Error> {
        Ok(())
    }
}

impl ResidentProvider for Mailer {}

/// A slot-less derived resource pins nothing.
#[derive(Resource)]
struct Plain;

struct ApiToken;

impl Zeroize for ApiToken {
    fn zeroize(&mut self) {}
}

impl Component for ApiToken {
    type Kind = kind::Credential;
    type Config = ();

    const KEY: &'static str = "derived.api_token";

    fn metadata() -> Metadata {
        Metadata::new(
            nebula_credential::metadata_name!("ApiToken"),
            "managed facade derive fixture",
        )
    }
}

impl Credential for ApiToken {
    type Scheme = SecretToken;
    type State = SecretToken;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        _properties: &(),
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            SecretString::new("token"),
        )))
    }
}

/// Reports which slots the unit pinned.
#[derive(serde::Serialize, serde::Deserialize)]
struct ReadSlots;

impl Operation<Mailer> for ReadSlots {
    type Output = (bool, bool);
    const KEY: &'static str = "mailer.read_slots";
    const EFFECT: Effect = Effect::Read;

    async fn run(self, cx: &mut OperationCx<'_, Mailer>) -> Result<Self::Output, OperationError> {
        cx.call(Cost::FREE, async |(), credentials| {
            let smtp: Option<&CredentialGuard<ApiToken>> = credentials.smtp();
            // The alias slot pins the credential's projected scheme.
            let api: Option<&CredentialGuard<SecretToken>> = credentials.api();
            Ok((smtp.is_some(), api.is_some()))
        })
        .await
    }
}

fn mailer(smtp: Option<Arc<CredentialGuard<ApiToken>>>) -> Mailer {
    let mailer = Mailer {
        smtp: SlotCell::empty(),
        api: CredentialSlot::<ApiToken>::empty(),
    };
    if let Some(guard) = smtp {
        mailer.smtp.store(guard);
    }
    mailer
}

#[test]
fn the_derive_pins_each_slot_once_and_a_rotation_reaches_the_next_pin() {
    let first = Arc::new(CredentialGuard::new(ApiToken));
    let second = Arc::new(CredentialGuard::new(ApiToken));
    let resource = mailer(Some(Arc::clone(&first)));
    let pinned = resource.pin_slots();
    resource.smtp.store(Arc::clone(&second));

    assert!(
        pinned
            .smtp()
            .is_some_and(|guard| std::ptr::eq(guard, Arc::as_ptr(&first))),
        "the pin keeps the guard it loaded"
    );
    assert!(pinned.api().is_none(), "an unbound slot pins None");
    assert_eq!(
        format!("{pinned:?}"),
        "MailerPinnedSlots { smtp: true, api: false }",
        "Debug names the slots, never the material"
    );
    assert!(
        resource
            .pin_slots()
            .smtp()
            .is_some_and(|guard| std::ptr::eq(guard, Arc::as_ptr(&second))),
        "the next pin sees the rotation"
    );

    let (): <Plain as PinSlots>::Pinned = Plain.pin_slots();
}

#[test]
fn a_slot_is_required_unless_the_field_says_optional() {
    let required: Vec<_> = Mailer::dependencies()
        .slot_fields()
        .iter()
        .map(|slot| (slot.slot_key, slot.required))
        .collect();
    assert_eq!(required, [("smtp", true), ("api", false)]);
}

#[tokio::test]
async fn a_unit_reads_the_derived_pin_through_its_attempt() {
    let manager = Manager::new();
    manager
        .register(RegistrationSpec {
            resource: mailer(Some(Arc::new(CredentialGuard::new(ApiToken)))),
            config: MailerConfig { version: 1 },
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: Resident::new(ResidentConfig::default()),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register");
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let managed = manager.handle::<Mailer>(&ctx).expect("row handle");
    assert_eq!(
        managed.submit(ReadSlots).await.expect("read"),
        (true, false)
    );
}
