//! `Patch<T>`: a field that says what to do with a stored value. What the derive
//! accepts, what the server checks, what the action reads and what the form shows.

use nebula_schema::{
    AuthoredValue, CompiledProgram, EnumSelect, EvalFuture, ExpressionContext, ExpressionMode,
    File, HasSchema, LoaderContext, LoaderResult, OptionSource, Patch, Property, Schema,
    SecretInput, SelectOption, SourceRequest, ValidationError, ValidationReport, loaders_of,
    schema_of,
};
use pretty_assertions::assert_eq;
use rstest::rstest;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use zeroize::{Zeroize, ZeroizeOnDrop};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, EnumSelect)]
#[serde(rename_all = "snake_case")]
enum Priority {
    Low,
    High,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
#[schema(at_least_one(street, city))]
struct Address {
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    street: Option<String>,
    #[property(display(visible_when(eq(field(kind), "home"))))]
    #[serde(skip_serializing_if = "Option::is_none")]
    city: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
enum Owner {
    Nobody,
    Team(Address),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
#[schema(at_least_one(
    title, estimate, urgent, priority, tags, address, visits, owner, scan, extra
))]
struct Update {
    #[property(
        display(
            label = "Title",
            description = "As people see it",
            placeholder = "Fix login"
        ),
        validate(length(min = 3, max = 8))
    )]
    #[serde(skip_serializing_if = "Patch::is_keep")]
    title: Patch<String>,
    #[serde(alias = "hours")]
    #[property(display(group = "Work"), validate(range(1..=40)))]
    #[serde(skip_serializing_if = "Patch::is_keep")]
    estimate: Patch<u8>,
    #[serde(skip_serializing_if = "Patch::is_keep")]
    urgent: Patch<bool>,
    #[serde(skip_serializing_if = "Patch::is_keep")]
    priority: Patch<Priority>,
    #[property(validate(items(max = 2)))]
    #[serde(skip_serializing_if = "Patch::is_keep")]
    tags: Patch<Vec<String>>,
    #[serde(skip_serializing_if = "Patch::is_keep")]
    address: Patch<Address>,
    #[serde(skip_serializing_if = "Patch::is_keep")]
    visits: Patch<Vec<Address>>,
    #[serde(skip_serializing_if = "Patch::is_keep")]
    owner: Patch<Owner>,
    #[serde(skip_serializing_if = "Patch::is_keep")]
    scan: Patch<File>,
    #[serde(skip_serializing_if = "Patch::is_keep")]
    extra: Patch<Value>,
}

/// An update in which only the title may change.
fn retitled(title: Patch<String>) -> Update {
    Update {
        title,
        estimate: Patch::Keep,
        urgent: Patch::Keep,
        priority: Patch::Keep,
        tags: Patch::Keep,
        address: Patch::Keep,
        visits: Patch::Keep,
        owner: Patch::Keep,
        scan: Patch::Keep,
        extra: Patch::Keep,
    }
}

fn read<T: HasSchema + DeserializeOwned>(wire: Value) -> T {
    schema_of::<T>()
        .unwrap()
        .validate(AuthoredValue::from_data(wire).unwrap())
        .unwrap()
        .resolve_data()
        .unwrap()
        .into_typed()
        .unwrap()
}

/// Path and code of every violation, sorted.
fn violations<T: HasSchema>(wire: Value) -> Vec<String> {
    let schema = schema_of::<T>().unwrap();
    schema
        .validate(schema.values_from_wire(wire).unwrap())
        .err()
        .map_or_else(Vec::new, |report| found_in(&report))
}

fn found_in(report: &ValidationReport) -> Vec<String> {
    let mut found: Vec<_> = report
        .errors()
        .map(|error| format!("{} {}", error.path(), error.code()))
        .collect();
    found.sort();
    found
}

fn form_fields<T: HasSchema>() -> Value {
    let form = schema_of::<T>().unwrap().form().unwrap();
    serde_json::to_value(form).unwrap()["root"]["fields"].take()
}

#[test]
fn each_answer_has_one_spelling() {
    assert_eq!(
        read::<Update>(json!({"title": {"mode": "clear"}})),
        retitled(Patch::Clear)
    );
    assert_eq!(
        read::<Update>(json!({"title": {"mode": "set", "value": "Login"}})),
        retitled(Patch::Set("Login".to_owned()))
    );
}

#[test]
fn what_serde_writes_is_accepted_and_reads_back() {
    let address = Address {
        kind: Some("home".to_owned()),
        street: Some("Main 1".to_owned()),
        city: None,
    };
    let everything = Update {
        title: Patch::Set("Login".to_owned()),
        estimate: Patch::Set(8),
        urgent: Patch::Set(false),
        priority: Patch::Set(Priority::High),
        tags: Patch::Set(vec!["bug".to_owned()]),
        address: Patch::Set(address.clone()),
        visits: Patch::Set(vec![address.clone(), address.clone()]),
        owner: Patch::Set(Owner::Team(address)),
        scan: Patch::Clear,
        extra: Patch::Set(json!({"any": [1, 2]})),
    };
    for update in [everything, retitled(Patch::Clear)] {
        let wire = serde_json::to_value(&update).unwrap();
        assert_eq!(read::<Update>(wire), update);
    }
}

#[rstest]
#[case::nothing_changes(json!({}), &[" at_least_one"])]
#[case::null_is_no_answer(json!({"title": null}), &[" at_least_one", "/title type_mismatch"])]
#[case::clearing_is_a_change(json!({"title": {"mode": "clear"}}), &[])]
#[case::the_new_value_is_missing(json!({"title": {"mode": "set"}}), &["/title/value required"])]
#[case::an_empty_text_clears_nothing(
    json!({"title": {"mode": "set", "value": ""}}),
    &["/title/value required"]
)]
#[case::an_empty_list_clears_nothing(
    json!({"tags": {"mode": "set", "value": []}}),
    &["/tags/value required"]
)]
#[case::a_bare_value(json!({"title": "Login"}), &["/title type_mismatch"])]
#[case::an_unknown_answer(json!({"title": {"mode": "drop"}}), &["/title mode.invalid"])]
#[case::rules_of_the_value(
    json!({
        "title": {"mode": "set", "value": "ab"},
        "hours": {"mode": "set", "value": 41},
        "priority": {"mode": "set", "value": "urgent"},
        "tags": {"mode": "set", "value": ["a", "b", "c"]},
    }),
    &[
        "/estimate/value max",
        "/priority/value option.invalid",
        "/tags/value items.max",
        "/title/value min_length",
    ]
)]
#[case::rules_of_a_record(
    json!({
        "address": {"mode": "set", "value": {"kind": "home"}},
        "visits": {"mode": "set", "value": [{"street": "a"}, {"kind": "work"}]},
        "owner": {"mode": "set", "value": {"mode": "team", "value": {"kind": "home"}}},
    }),
    &[
        "/address/value at_least_one",
        "/owner/value/value at_least_one",
        "/visits/value/1 at_least_one",
    ]
)]
fn the_server_checks_the_answer_and_the_new_value(#[case] wire: Value, #[case] expected: &[&str]) {
    assert_eq!(violations::<Update>(wire), expected);
}

/// The answer of every expression.
struct Answer(Value);

impl ExpressionContext for Answer {
    fn evaluate<'a>(&'a self, _: &'a CompiledProgram) -> EvalFuture<'a> {
        Box::pin(async move { Ok(self.0.clone()) })
    }
}

#[rstest]
#[case::a_text(json!("Login"), Ok(Patch::Set("Login".to_owned())))]
#[case::nothing(Value::Null, Err(vec!["/title/value required".to_owned()]))]
#[case::an_empty_text(json!(""), Err(vec!["/title/value required".to_owned()]))]
#[tokio::test]
async fn an_expression_never_clears_by_accident(
    #[case] answer: Value,
    #[case] expected: Result<Patch<String>, Vec<String>>,
) {
    let schema = schema_of::<Update>().unwrap();
    let wire = json!({"title": {"mode": "set", "value": {"$expr": "$input.title"}}});
    let title = schema
        .validate(AuthoredValue::from_template_json(wire).unwrap())
        .unwrap()
        .resolve(&Answer(answer))
        .await
        .map(|values| values.into_typed::<Update>().unwrap().title)
        .map_err(|report| found_in(&report));
    assert_eq!(title, expected);
}

#[test]
fn the_form_offers_an_optional_choice() {
    let fields = form_fields::<Update>();
    assert_eq!(
        fields[0],
        json!({
            "key": "title",
            "label": "Title",
            "description": "As people see it",
            "placeholder": "Keep as is",
            "visible": "always",
            "required": "never",
            "expression": "allowed",
            "input": {
                "type": "mode",
                "variants": [
                    {
                        "key": "set",
                        "label": "Set",
                        "payload": {
                            "key": "set",
                            "label": "New value",
                            "placeholder": "Fix login",
                            "visible": "always",
                            "required": "always",
                            "expression": "allowed",
                            "constraints": {"min_length": 3, "max_length": 8},
                            "input": {"type": "string", "hint": "text", "widget": "plain"}
                        }
                    },
                    {"key": "clear", "label": "Clear"}
                ]
            }
        })
    );
    assert_eq!(fields[1]["group"], "Work");
}

#[test]
fn a_record_as_the_new_value_keeps_its_conditions() {
    let fields = form_fields::<Update>();
    let city = |record: &Value| record["input"]["fields"][2]["visible"]["when"]["path"].clone();
    let new_value = |field: &Value| field["input"]["variants"][0]["payload"].clone();

    assert_eq!(city(&new_value(&fields[5])), "/address/value/kind");
    assert_eq!(
        new_value(&fields[5])["rules"][0]["condition"]["paths"],
        json!(["/address/value/street", "/address/value/city"])
    );
    assert_eq!(
        city(&new_value(&fields[6])["input"]["item"]),
        "/visits/value/*/kind"
    );
    let team = &new_value(&fields[7])["input"]["variants"][1]["payload"];
    assert_eq!(city(team), "/owner/value/value/kind");
}

#[derive(Schema, Deserialize)]
#[schema(
    before(start, end, message = "End after the start"),
    condition(done, eq(field(state), "done")),
    rule(
        any(not(condition(done)), set(field(note))),
        message = "Say how it ended"
    )
)]
#[expect(dead_code, reason = "only the schema is read")]
struct Schedule {
    start: Patch<chrono::NaiveDate>,
    end: Option<chrono::NaiveDate>,
    state: Patch<String>,
    #[property(
        display(visible_when(condition(done))),
        input(required_when(condition(done)))
    )]
    note: Patch<String>,
}

#[rstest]
#[case::later(json!({"start": {"mode": "set", "value": "2026-01-01"}, "end": "2026-01-02"}), &[])]
#[case::earlier(
    json!({"start": {"mode": "set", "value": "2026-01-03"}, "end": "2026-01-02"}),
    &[" before"]
)]
#[case::cleared(json!({"start": {"mode": "clear"}, "end": "2026-01-02"}), &[])]
#[case::done(
    json!({"state": {"mode": "set", "value": "done"}}),
    &[" any_failed", "/note required"]
)]
#[case::explained(
    json!({"state": {"mode": "set", "value": "done"}, "note": {"mode": "clear"}}),
    &[]
)]
fn a_condition_reads_the_new_value(#[case] wire: Value, #[case] expected: &[&str]) {
    assert_eq!(violations::<Schedule>(wire), expected);
}

#[test]
fn the_form_names_the_new_value_in_a_condition() {
    let fields = form_fields::<Schedule>();
    let done = json!({"when": {"op": "eq", "path": "/state/value", "value": "done"}});
    assert_eq!(fields[3]["visible"], done);
    assert_eq!(fields[3]["required"], done);
    let payload = &fields[3]["input"]["variants"][0]["payload"];
    assert_eq!(payload["visible"], "always");
    assert_eq!(payload["required"], "always");
}

#[derive(Debug, Deserialize, Zeroize, ZeroizeOnDrop)]
struct Token(String);

impl SecretInput for Token {}

struct Channels;

impl OptionSource for Channels {
    type Access = ();
    const KEY: &'static str = "test.patch_channels";

    async fn load(context: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        Ok(vec![SelectOption::new(context.values.to_json(), "Seen")].into())
    }
}

#[derive(Schema, Deserialize)]
struct Settings {
    #[property(input(secret))]
    token: Patch<Token>,
    #[expect(dead_code, reason = "only the schema is read")]
    #[property(input(expressions = forbidden))]
    workspace: Patch<String>,
    #[expect(dead_code, reason = "only the schema is read")]
    #[property(options(source = Channels, depends_on(workspace)))]
    channel: Patch<String>,
}

#[test]
fn a_secret_stays_a_secret() {
    let schema = schema_of::<Settings>().unwrap();
    let wire = json!({"token": {"mode": "set", "value": "hunter2"}});
    let values = schema
        .validate(schema.values_from_wire(wire).unwrap())
        .unwrap()
        .resolve_data()
        .unwrap();
    assert!(!format!("{values:?}").contains("hunter2"));
    assert!(values.clone().into_typed::<Settings>().is_err());
    let settings: Settings = values.into_typed_exposing_secrets().unwrap();
    let Patch::Set(token) = settings.token else {
        panic!("a new token");
    };
    assert_eq!(token.0, "hunter2");

    assert_eq!(
        violations::<Settings>(json!({"token": {"mode": "set", "value": ""}})),
        ["/token/value required"]
    );
}

#[test]
fn a_ban_on_expressions_covers_the_whole_field() {
    let schema = schema_of::<Settings>().unwrap();
    let [_, Property::Mode(workspace), Property::Mode(channel)] = schema.properties() else {
        panic!("three changes");
    };
    assert_eq!(workspace.expression, ExpressionMode::Forbidden);
    assert_eq!(
        workspace.variants[0].field.expression(),
        &ExpressionMode::Forbidden
    );
    assert_eq!(channel.expression, ExpressionMode::Allowed);
}

#[tokio::test]
async fn a_source_offers_options_for_the_new_value() {
    let schema = schema_of::<Settings>().unwrap();
    let workspace = json!({"mode": "set", "value": "acme"});
    let request = SourceRequest::new(
        "/channel/value",
        json!({"workspace": workspace, "channel": {"mode": "set"}}),
    );
    let page = schema
        .load_field_options(&loaders_of::<Settings>(), request)
        .await
        .unwrap();
    assert_eq!(page.items[0].value, json!({ "workspace": workspace }));
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct ReadsSecret {
    #[property(input(secret))]
    token: Patch<Token>,
    #[property(display(visible_when(eq(field(token), "x"))))]
    note: Option<String>,
}

#[derive(Schema)]
#[schema(rule(not(eq(field(token), "x")), message = "Not this one"))]
#[expect(dead_code, reason = "only the schema is read")]
struct RuleReadsSecret {
    #[property(input(secret))]
    token: Patch<Token>,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct AsksForSecret {
    #[property(input(secret))]
    token: Patch<Token>,
    #[property(display(visible_when(set(field(token)))))]
    note: Option<String>,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Impossible {
    count: Patch<u8>,
    #[property(display(visible_when(eq(field(count), "many"))))]
    note: Option<String>,
}

#[derive(Schema)]
#[schema(before(first, last))]
#[expect(dead_code, reason = "only the schema is read")]
struct NoOrder {
    first: Patch<String>,
    last: Patch<String>,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Circle {
    #[property(display(visible_when(eq(field(right), "x"))))]
    left: Patch<String>,
    #[property(display(visible_when(eq(field(left), "x"))))]
    right: Patch<String>,
}

#[test]
fn conditions_on_a_change_are_checked_as_on_a_value() {
    let refused = |schema: Result<_, ValidationReport>| found_in(&schema.map(drop).unwrap_err());
    assert_eq!(
        refused(schema_of::<ReadsSecret>()),
        ["/note secret.predicate_on_value"]
    );
    assert_eq!(
        refused(schema_of::<RuleReadsSecret>()),
        [" secret.predicate_on_value"]
    );
    assert!(schema_of::<AsksForSecret>().is_ok());
    assert_eq!(
        refused(schema_of::<Impossible>()),
        ["/note rule.impossible_value"]
    );
    assert_eq!(refused(schema_of::<NoOrder>()), [" rule.no_order"]);
    assert_eq!(refused(schema_of::<Circle>()), ["/right visibility_cycle"]);
}

#[test]
fn a_change_becomes_the_member_of_a_json_body() {
    assert!(Patch::<u8>::default().is_keep());
    assert_eq!(Patch::<u8>::Keep.into_change(), None);
    assert_eq!(Patch::<u8>::Clear.into_change(), Some(None));
    assert_eq!(Patch::Set(1).as_ref().into_change(), Some(Some(&1)));
    assert_eq!(Patch::<&u8>::Clear, Patch::Clear.as_ref());
    assert_eq!(Patch::<&u8>::Keep, Patch::Keep.as_ref());
}
