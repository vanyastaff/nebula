use nebula_schema::{
    AuthoredValue, LoaderContext, OptionSource, Schema, SelectOption, loaders_of, schema_of,
};
use serde_json::{Value, json};

use super::*;

const SECRET: &str = "provider said: token sk-live-1";

/// Answers, hangs, fails or panics as the form's `behavior` says.
struct Channels;

impl OptionSource for Channels {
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
    options: &FormOptions,
    workspace: &str,
    field: &str,
    values: Value,
) -> Result<Vec<SelectOption>, FormOptionsError> {
    let schema = schema_of::<Message>().expect("valid schema");
    options
        .load(
            &scope(workspace),
            &schema,
            &loaders_of::<Message>(),
            FieldOptionsRequest::new(field, values),
        )
        .await
        .map(|page| page.items)
}

#[tokio::test]
async fn loads_and_leaves_no_trace_of_the_workspace() {
    let options = FormOptions::default();

    let items = load(&options, "ws_a", "/channel", json!({"behavior": "answer"}))
        .await
        .expect("options load");

    assert_eq!(items, [SelectOption::new("C1", "general")]);
    assert!(options.limits.workspaces.lock().is_empty());
}

#[tokio::test]
async fn a_request_that_does_not_fit_the_form_is_the_callers() {
    let options = FormOptions::default();

    for (field, code) in [
        ("/nope", "field.not_found"),
        ("/behavior", "field.type_mismatch"),
    ] {
        let error = load(&options, "ws_a", field, json!({}))
            .await
            .expect_err("not a field with a source");
        assert!(
            matches!(&error, FormOptionsError::Request(cause) if cause.code() == code),
            "{field}: {error:?}"
        );
    }
}

#[tokio::test]
async fn a_failing_or_panicking_source_is_reported_without_its_words() {
    let options = FormOptions::default();

    for behavior in ["fail", "panic"] {
        let error = load(&options, "ws_a", "/channel", json!({"behavior": behavior}))
            .await
            .expect_err("the source fails");
        assert!(matches!(error, FormOptionsError::Source), "{behavior}");
        assert!(!format!("{error} {error:?}").contains(SECRET));
    }
    assert!(options.limits.workspaces.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_source_that_never_answers_is_dropped() {
    let options = FormOptions::default();

    let error = load(&options, "ws_a", "/channel", json!({"behavior": "hang"}))
        .await
        .expect_err("the source hangs");

    assert!(matches!(error, FormOptionsError::TimedOut));
    assert!(options.limits.workspaces.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn one_workspace_cannot_hold_up_another() {
    let options = FormOptions::with_limits(LOAD_TIMEOUT, WAIT_TIMEOUT, 1);
    let hanging = tokio::spawn({
        let options = options.clone();
        async move { load(&options, "ws_a", "/channel", json!({"behavior": "hang"})).await }
    });
    tokio::task::yield_now().await;

    let (same, other) = tokio::join!(
        load(&options, "ws_a", "/channel", json!({})),
        load(&options, "ws_b", "/channel", json!({})),
    );

    assert!(matches!(same, Err(FormOptionsError::Busy)));
    assert_eq!(other.expect("another workspace has its own share").len(), 1);
    assert!(matches!(
        hanging.await.expect("task completes"),
        Err(FormOptionsError::TimedOut)
    ));
    assert!(options.limits.workspaces.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_waiting_request_takes_its_turn() {
    let options = FormOptions::with_limits(Duration::from_secs(1), WAIT_TIMEOUT, 1);

    let (hanging, waiting) = tokio::join!(
        load(&options, "ws_a", "/channel", json!({"behavior": "hang"})),
        load(&options, "ws_a", "/channel", json!({})),
    );

    assert!(matches!(hanging, Err(FormOptionsError::TimedOut)));
    assert_eq!(waiting.expect("the turn came").len(), 1);
}
