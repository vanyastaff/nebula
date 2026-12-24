//! Associated-type schema failures prevent factory construction.

use std::assert_matches;
use std::sync::atomic::{AtomicUsize, Ordering};

use nebula_action::{
    Action, ActionAdmissionError, ActionContext, ActionError, ActionFactory, ActionResult,
    CredentialHandle, GenericStatelessFactory, MetadataBuildError, StatelessAction,
};
use nebula_credential::{BearerTokenCredential, WithCredential};
use nebula_schema::{
    HasSchema, LoaderContext, LoaderResult, OptionSource, Schema, SelectOption, ValidSchema,
    ValidationError, ValidationReport,
};
use serde::Deserialize;

static SCHEMA_CALLS: AtomicUsize = AtomicUsize::new(0);

#[derive(Deserialize)]
struct RejectedInput;

impl HasSchema for RejectedInput {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        SCHEMA_CALLS.fetch_add(1, Ordering::SeqCst);
        Err(ValidationError::builder("test.invalid_schema")
            .message("authored_private_schema_text")
            .build()
            .into())
    }
}

#[derive(Action)]
#[action(key = "test.rejected_schema", name = "Rejected schema", description = "Schema admission probe", input = RejectedInput, output = ())]
struct RejectedAction;

impl StatelessAction for RejectedAction {
    async fn execute(
        &self,
        _: RejectedInput,
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<()>, ActionError> {
        Ok(ActionResult::success(()))
    }
}

#[test]
fn input_schema_failure_prevents_factory_construction() {
    SCHEMA_CALLS.store(0, Ordering::SeqCst);
    let Err(error) = GenericStatelessFactory::<RejectedAction>::new() else {
        panic!("invalid schema cannot produce a factory");
    };
    assert_matches!(
        &error,
        ActionAdmissionError::Schema(MetadataBuildError::Schema(report))
            if report.errors().next().unwrap().code() == "test.invalid_schema"
    );
    assert!(!format!("{error}: {error:?}").contains("authored_private_schema_text"));
    assert_eq!(
        SCHEMA_CALLS.load(Ordering::SeqCst),
        1,
        "factory construction must attempt the input schema exactly once"
    );
}

static OUTPUT_SCHEMA_CALLS: AtomicUsize = AtomicUsize::new(0);

struct RejectedOutput;

impl serde::Serialize for RejectedOutput {
    fn serialize<S>(&self, _: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        unreachable!("a rejected output schema is never executed")
    }
}

impl HasSchema for RejectedOutput {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        OUTPUT_SCHEMA_CALLS.fetch_add(1, Ordering::SeqCst);
        Err(ValidationError::builder("test.invalid_output_schema")
            .message("authored_private_output_schema_text")
            .build()
            .into())
    }
}

type UnitInput = ();

#[derive(Action)]
#[action(key = "test.rejected_output_schema", name = "Rejected output schema", description = "Output schema admission probe", input = UnitInput, output = RejectedOutput)]
struct OutputRejectedAction;

impl StatelessAction for OutputRejectedAction {
    async fn execute(
        &self,
        (): (),
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<RejectedOutput>, ActionError> {
        Ok(ActionResult::success(RejectedOutput))
    }
}

#[test]
fn output_schema_failure_prevents_factory_construction() {
    OUTPUT_SCHEMA_CALLS.store(0, Ordering::SeqCst);
    let Err(error) = GenericStatelessFactory::<OutputRejectedAction>::new() else {
        panic!("invalid output schema cannot produce a factory");
    };
    assert_matches!(
        &error,
        ActionAdmissionError::Schema(MetadataBuildError::Schema(report))
            if report.errors().next().unwrap().code() == "test.invalid_output_schema"
    );
    assert!(!format!("{error}: {error:?}").contains("authored_private_output_schema_text"));
    assert_eq!(OUTPUT_SCHEMA_CALLS.load(Ordering::SeqCst), 1);
}

#[derive(serde::Serialize)]
struct HistoricalOutput;

impl HasSchema for HistoricalOutput {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        Ok(serde_json::from_value(serde_json::json!({
            "kind": "scalar", "scalar": {"version": 1, "type": "null"}
        }))
        .expect("historical scalar evidence decodes"))
    }
}

#[derive(Action)]
#[action(key = "test.historical_output", name = "Historical output", description = "Policy admission probe", input = UnitInput, output = HistoricalOutput)]
struct HistoricalOutputAction;

impl StatelessAction for HistoricalOutputAction {
    async fn execute(
        &self,
        (): (),
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<HistoricalOutput>, ActionError> {
        Ok(ActionResult::success(HistoricalOutput))
    }
}

#[test]
fn historical_output_schema_cannot_acquire_factory_authority() {
    let Err(error) = GenericStatelessFactory::<HistoricalOutputAction>::new() else {
        panic!("historical output schema cannot produce a factory");
    };
    assert_matches!(&error, ActionAdmissionError::Schema(MetadataBuildError::Schema(report))
        if report.errors().any(|error| error.code() == "schema.unsupported_policy"));
}

/// Two sources that claim one key: the form could ask the wrong one.
struct Channels;
struct Users;

impl OptionSource for Channels {
    type Access = ();
    const KEY: &'static str = "chat.lookup";

    async fn load(_: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        Ok(vec![].into())
    }
}

impl OptionSource for Users {
    type Access = ();
    const KEY: &'static str = "chat.lookup";

    async fn load(_: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        Ok(vec![].into())
    }
}

#[derive(Deserialize, Schema)]
#[expect(dead_code, reason = "only the schema is admitted")]
struct Clashing {
    #[property(options(source = Channels))]
    channel: String,
    #[property(options(source = Users))]
    user: String,
}

#[derive(Deserialize, Schema)]
#[expect(dead_code, reason = "only the schema is admitted")]
struct Loaded {
    #[property(options(source = Channels))]
    channel: String,
}

#[derive(Action)]
#[action(key = "test.clashing_sources", name = "Clashing sources", description = "Option source admission probe", input = Clashing, output = ())]
struct ClashingAction;

#[derive(Action)]
#[action(key = "test.loaded_options", name = "Loaded options", description = "Option source probe", input = Loaded, output = ())]
struct LoadedAction;

impl StatelessAction for ClashingAction {
    async fn execute(
        &self,
        _: Clashing,
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<()>, ActionError> {
        Ok(ActionResult::success(()))
    }
}

impl StatelessAction for LoadedAction {
    async fn execute(
        &self,
        _: Loaded,
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<()>, ActionError> {
        Ok(ActionResult::success(()))
    }
}

#[test]
fn a_factory_hands_out_the_loaders_of_an_admitted_form() {
    let factory = GenericStatelessFactory::<LoadedAction>::new().expect("the source is registered");

    factory
        .definition()
        .base()
        .schema()
        .check_loaders(&factory.loaders())
        .expect("the loaders cover the schema");
}

#[test]
fn option_sources_that_share_a_key_prevent_factory_construction() {
    let Err(error) = GenericStatelessFactory::<ClashingAction>::new() else {
        panic!("an ambiguous source cannot produce a factory");
    };

    assert_matches!(
        &error,
        ActionAdmissionError::Schema(MetadataBuildError::Schema(report))
            if report.errors().next().unwrap().code() == "loader.duplicate_key"
    );
}

/// Lists the channels that a token can see.
struct OwnChannels;

impl OptionSource for OwnChannels {
    type Access = WithCredential<BearerTokenCredential>;
    const KEY: &'static str = "chat.own_channels";

    async fn load(
        _: LoaderContext<Self::Access>,
    ) -> Result<LoaderResult<SelectOption>, ValidationError> {
        Ok(vec![].into())
    }
}

#[derive(Deserialize, Schema)]
#[expect(dead_code, reason = "only the schema is admitted")]
struct Post {
    #[property(options(source = OwnChannels))]
    channel: String,
}

macro_rules! posting_action {
    ($name:ident, $key:literal, { $($slot:ident),* }) => {
        /// Posts to a channel.
        #[derive(Action)]
        #[action(key = $key, input = Post, output = ())]
        struct $name {
            $(
                #[credential]
                #[expect(dead_code, reason = "only the slot is admitted")]
                $slot: CredentialHandle<BearerTokenCredential>,
            )*
        }

        impl StatelessAction for $name {
            async fn execute(
                &self,
                _: Post,
                _: &(impl ActionContext + ?Sized),
            ) -> Result<ActionResult<()>, ActionError> {
                Ok(ActionResult::success(()))
            }
        }
    };
}

posting_action!(PostAsAccount, "test.post_as_account", { account });
posting_action!(PostAsNobody, "test.post_as_nobody", {});
posting_action!(PostAsEither, "test.post_as_either", { sender, reader });

#[test]
fn a_source_needs_exactly_one_slot_for_its_credential() {
    GenericStatelessFactory::<PostAsAccount>::new().expect("the slot gives the source its token");

    let nobody = GenericStatelessFactory::<PostAsNobody>::new().map(drop);
    let either = GenericStatelessFactory::<PostAsEither>::new().map(drop);
    for (refused, code) in [
        (nobody, "loader.no_credential_slot"),
        (either, "loader.ambiguous_credential_slot"),
    ] {
        assert_matches!(
            &refused,
            Err(ActionAdmissionError::Schema(MetadataBuildError::Schema(report)))
                if report.errors().next().unwrap().code() == code
        );
    }
}
