use std::pin::Pin;

use nebula_action::{
    Action, ActionError, ActionResult, CredentialHandle, GenericStatelessFactory, StatelessAction,
};
use nebula_credential::{
    AllowedHosts, BearerTokenCredential, CredentialGuard, CredentialGuardMetadata, CredentialKey,
    ErasedCredentialGuard, SecretString, SecretToken, WithCredential,
};
use nebula_schema::{
    AuthoredValue, FieldSource, LoaderContext, OptionSource, Property, Schema, SelectOption,
    SourceField, loaders_of, schema_of,
};
use serde_json::{Value, json};

use super::*;

const SECRET: &str = "provider said: token sk-live-1";

/// Answers, hangs, fails or panics as the form's `behavior` says.
struct Channels;

impl OptionSource for Channels {
    type Access = ();
    const KEY: &'static str = "test.channels";

    async fn load(context: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        match context
            .values
            .get("behavior")
            .and_then(AuthoredValue::as_str)
        {
            Some("hang") => std::future::pending().await,
            Some("fail") => Err(ValidationError::builder("chat.down")
                .message(SECRET)
                .build()),
            Some("panic") => panic!("{SECRET}"),
            _ => Ok(vec![SelectOption::new("C1", "general")].into()),
        }
    }
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema of the form is used")]
struct Message {
    behavior: String,
    #[property(options(source = Channels, depends_on(behavior)))]
    channel: String,
}

fn scope(workspace: &str) -> Scope {
    Scope::new(workspace, "org")
}

async fn load(
    sources: &FormSources,
    workspace: &str,
    field: &str,
    values: Value,
) -> Result<Vec<SelectOption>, FormSourceError> {
    let form = Form {
        schema: &schema_of::<Message>().expect("valid schema"),
        dependencies: &Dependencies::new(),
        loaders: loaders_of::<Message>(),
    };
    let request = SourceRequest::new(field, values);
    sources
        .options(&scope(workspace), &form, &ChosenCredentials::new(), request)
        .await
        .map(|page| page.items)
}

#[tokio::test]
async fn loads_and_leaves_no_trace_of_the_workspace() {
    let sources = FormSources::default();

    let items = load(&sources, "ws_a", "/channel", json!({"behavior": "answer"}))
        .await
        .expect("options load");

    assert_eq!(items, [SelectOption::new("C1", "general")]);
    assert!(sources.limits.workspaces.lock().is_empty());
}

#[tokio::test]
async fn a_request_that_does_not_fit_the_form_is_the_callers() {
    let sources = FormSources::default();

    for (field, code) in [
        ("/nope", "field.not_found"),
        ("/behavior", "field.type_mismatch"),
    ] {
        let error = load(&sources, "ws_a", field, json!({}))
            .await
            .expect_err("not a field with a source");
        assert!(
            matches!(&error, FormSourceError::Request(cause) if cause.code() == code),
            "{field}: {error:?}"
        );
    }
}

#[tokio::test]
async fn a_failing_or_panicking_source_is_reported_without_its_words() {
    let sources = FormSources::default();

    for behavior in ["fail", "panic"] {
        let error = load(&sources, "ws_a", "/channel", json!({"behavior": behavior}))
            .await
            .expect_err("the source fails");
        assert!(matches!(error, FormSourceError::Source), "{behavior}");
        assert!(!format!("{error} {error:?}").contains(SECRET));
    }
    assert!(sources.limits.workspaces.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_source_that_never_answers_is_dropped() {
    let sources = FormSources::default();

    let error = load(&sources, "ws_a", "/channel", json!({"behavior": "hang"}))
        .await
        .expect_err("the source hangs");

    assert!(matches!(error, FormSourceError::TimedOut));
    assert!(sources.limits.workspaces.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn one_workspace_cannot_hold_up_another() {
    let sources = FormSources::with_limits(LOAD_TIMEOUT, WAIT_TIMEOUT, 1);
    let hanging = tokio::spawn({
        let sources = sources.clone();
        async move { load(&sources, "ws_a", "/channel", json!({"behavior": "hang"})).await }
    });
    tokio::task::yield_now().await;

    let (same, other) = tokio::join!(
        load(&sources, "ws_a", "/channel", json!({})),
        load(&sources, "ws_b", "/channel", json!({})),
    );

    assert!(matches!(same, Err(FormSourceError::Busy)));
    assert_eq!(other.expect("another workspace has its own share").len(), 1);
    assert!(matches!(
        hanging.await.expect("task completes"),
        Err(FormSourceError::TimedOut)
    ));
    assert!(sources.limits.workspaces.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_waiting_request_takes_its_turn() {
    let sources = FormSources::with_limits(Duration::from_secs(1), WAIT_TIMEOUT, 1);

    let (hanging, waiting) = tokio::join!(
        load(&sources, "ws_a", "/channel", json!({"behavior": "hang"})),
        load(&sources, "ws_a", "/channel", json!({})),
    );

    assert!(matches!(hanging, Err(FormSourceError::TimedOut)));
    assert_eq!(waiting.expect("the turn came").len(), 1);
}

/// Lists what the token can see.
struct Repositories;

impl OptionSource for Repositories {
    type Access = WithCredential<BearerTokenCredential>;
    const KEY: &'static str = "test.repositories";

    async fn load(
        context: LoaderContext<Self::Access>,
    ) -> Result<LoaderResult<SelectOption>, ValidationError> {
        let seen = format!("seen by {}", context.access.token().expose_secret());
        Ok(vec![SelectOption::new("R1", seen)].into())
    }
}

/// The columns of a table that the token can see.
struct Columns;

impl FieldSource for Columns {
    type Access = WithCredential<BearerTokenCredential>;
    const KEY: &'static str = "test.columns";

    async fn load(
        context: LoaderContext<Self::Access>,
    ) -> Result<Vec<SourceField>, ValidationError> {
        let seen = format!("seen by {}", context.access.token().expose_secret());
        Ok(vec![SourceField::new(seen, Property::string)])
    }
}

#[derive(Schema, serde::Deserialize)]
struct Report {
    #[property(options(source = Repositories))]
    repository: String,
    #[property(options(source = Channels))]
    channel: String,
    #[property(fields(source = Columns))]
    row: Option<serde_json::Map<String, Value>>,
}

/// Sends a report.
#[derive(Action)]
#[action(key = "test.report", input = Report, output = Value, read_only)]
struct SendReport {
    #[credential]
    account: CredentialHandle<BearerTokenCredential>,
}

impl StatelessAction for SendReport {
    async fn execute(
        &self,
        input: Report,
        _: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<Value>, ActionError> {
        let form = json!([input.repository, input.channel, input.row]);
        Ok(ActionResult::success(json!([
            form,
            self.account.token().expose_secret().len()
        ])))
    }
}

/// Keeps one credential of the workspace `ws_a`, or fails as told.
struct Vault {
    id: CredentialId,
    fails: Option<CredentialSlotResolveError>,
    hosts: Option<AllowedHosts>,
}

impl CredentialSlotResolver for Vault {
    fn resolve_slot<'a>(
        &'a self,
        tenant: &'a TenantScope,
        credential_id: CredentialId,
        expected_key: CredentialKey,
        _: Capabilities,
        _: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<ErasedCredentialGuard, CredentialSlotResolveError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            if let Some(error) = self.fails {
                return Err(error);
            }
            if *tenant != TenantScope::from_scope(&scope("ws_a")) || credential_id != self.id {
                return Err(CredentialSlotResolveError::NotFound);
            }
            let mut metadata = CredentialGuardMetadata::new(credential_id, expected_key, 1, 1);
            if let Some(hosts) = &self.hosts {
                metadata = metadata.with_allowed_hosts(hosts.clone());
            }
            Ok(ErasedCredentialGuard::from_typed(
                CredentialGuard::new(SecretToken::new(SecretString::new("tok-1"))),
                metadata,
            ))
        })
    }
}

fn vault(fails: Option<CredentialSlotResolveError>) -> (FormSources, ChosenCredentials) {
    vault_with_hosts(fails, None)
}

fn vault_with_hosts(
    fails: Option<CredentialSlotResolveError>,
    hosts: Option<AllowedHosts>,
) -> (FormSources, ChosenCredentials) {
    let id = CredentialId::new();
    let chosen = ChosenCredentials::from([("account".to_owned(), id.to_string())]);
    let sources = FormSources::default().with_credentials(Arc::new(Vault { id, fails, hosts }));
    (sources, chosen)
}

async fn repositories(
    sources: &FormSources,
    workspace: &str,
    chosen: &ChosenCredentials,
) -> Result<Vec<SelectOption>, FormSourceError> {
    let factory = GenericStatelessFactory::<SendReport>::new().expect("the action admits");
    let request = SourceRequest::new("/repository", json!({}));
    sources
        .options_for_action(&scope(workspace), &factory, chosen, request)
        .await
        .map(|page| page.items)
}

#[tokio::test]
async fn a_source_works_with_the_credential_chosen_for_the_slot() {
    let (sources, chosen) = vault(None);

    let items = repositories(&sources, "ws_a", &chosen).await;
    assert_eq!(
        items.expect("options load"),
        [SelectOption::new("R1", "seen by tok-1")]
    );

    let factory = GenericStatelessFactory::<SendReport>::new().expect("the action admits");
    let fields = sources
        .fields_for_action(
            &scope("ws_a"),
            &factory,
            &chosen,
            SourceRequest::new("/row", json!({})),
        )
        .await
        .expect("fields load");
    assert_eq!(fields[0].key, "seen by tok-1");
}

#[tokio::test]
async fn a_source_without_a_credential_asks_for_none() {
    let factory = GenericStatelessFactory::<SendReport>::new().expect("the action admits");

    let page = FormSources::default()
        .options_for_action(
            &scope("ws_a"),
            &factory,
            &ChosenCredentials::new(),
            SourceRequest::new("/channel", json!({})),
        )
        .await
        .expect("options load");

    assert_eq!(page.items.len(), 1);
}

/// A source can take the address it calls from the form.
#[tokio::test]
async fn a_credential_with_a_list_of_hosts_is_not_given_to_a_source() {
    let hosts = AllowedHosts::parse(["api.example.com"]).expect("valid hosts");
    let (sources, chosen) = vault_with_hosts(None, Some(hosts));

    let refused = repositories(&sources, "ws_a", &chosen).await;

    assert!(
        matches!(&refused, Err(FormSourceError::LimitedCredential { slot }) if slot == "account"),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_credential_that_cannot_be_used_is_named_by_its_slot() {
    let (sources, chosen) = vault(None);

    let none = repositories(&sources, "ws_a", &ChosenCredentials::new()).await;
    assert!(
        matches!(&none, Err(FormSourceError::NoCredential { slot }) if slot == "account"),
        "{none:?}"
    );

    let no_id = ChosenCredentials::from([("account".to_owned(), "mine".to_owned())]);
    let (revoked, _) = vault(Some(CredentialSlotResolveError::Revoked));
    for (sources, workspace, chosen, expected) in [
        (
            &sources,
            "ws_a",
            &no_id,
            CredentialSlotResolveError::NotFound,
        ),
        (
            &sources,
            "ws_b",
            &chosen,
            CredentialSlotResolveError::NotFound,
        ),
        (
            &revoked,
            "ws_a",
            &chosen,
            CredentialSlotResolveError::Revoked,
        ),
    ] {
        let refused = repositories(sources, workspace, chosen).await;
        assert!(
            matches!(
                &refused,
                Err(FormSourceError::Credential { slot, reason })
                    if slot == "account" && *reason == expected
            ),
            "{refused:?}"
        );
    }

    let unwired = repositories(&FormSources::default(), "ws_a", &chosen).await;
    assert!(matches!(unwired, Err(FormSourceError::NoCredentialStore)));
}
