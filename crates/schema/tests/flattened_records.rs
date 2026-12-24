//! `#[serde(flatten)]`: a struct that lends its fields to the records around it.
//! What the server checks, what the action reads and what the form shows.

use nebula_schema::{
    AuthoredValue, HasSchema, LoaderContext, LoaderResult, OptionSource, Patch, Schema,
    SecretInput, SelectOption, SourceRequest, ValidationError, ValidationReport, loaders_of,
    schema_of,
};
use pretty_assertions::assert_eq;
use rstest::rstest;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Where the pages of a list are cut, the same for every "list" action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "camelCase")]
#[schema(ordered(page, last_page, message = "The last page is before the first"))]
struct Paging {
    #[property(display(label = "Page", group = "Pages"), validate(range(1..=100)))]
    page: u8,
    #[serde(alias = "until", skip_serializing_if = "Option::is_none")]
    #[property(display(visible_when(set(field(page)))))]
    last_page: Option<u8>,
}

/// How long to wait, flattened into [`Common`], which is flattened further.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
struct Waiting {
    #[serde(skip_serializing_if = "Option::is_none")]
    seconds: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
struct Common {
    #[serde(skip_serializing_if = "Patch::is_keep")]
    note: Patch<String>,
    #[serde(flatten)]
    waiting: Waiting,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
#[schema(at_least_one(owner, team))]
struct ListIssues {
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(flatten)]
    paging: Paging,
    #[serde(skip_serializing_if = "Option::is_none")]
    team: Option<String>,
    #[serde(flatten)]
    common: Common,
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

fn form<T: HasSchema>() -> Value {
    let form = schema_of::<T>().unwrap().form().unwrap();
    serde_json::to_value(form).unwrap()
}

#[test]
fn what_serde_writes_is_accepted_and_reads_back() {
    let issues = ListIssues {
        owner: Some("ada".to_owned()),
        paging: Paging {
            page: 2,
            last_page: Some(3),
        },
        team: None,
        common: Common {
            note: Patch::Set("hello".to_owned()),
            waiting: Waiting {
                seconds: Some(70_000),
            },
        },
    };
    let wire = serde_json::to_value(&issues).unwrap();
    assert_eq!(
        wire,
        json!({
            "owner": "ada",
            "page": 2,
            "lastPage": 3,
            "note": {"mode": "set", "value": "hello"},
            "seconds": 70_000,
        })
    );
    assert_eq!(read::<ListIssues>(wire), issues);
}

#[test]
fn absent_fields_and_other_names_are_read_as_without_flatten() {
    let issues: ListIssues = read(json!({"team": "core", "page": 1, "until": 4}));
    assert_eq!(issues.paging.last_page, Some(4));
    assert_eq!(issues.common.note, Patch::Keep);
    assert_eq!(issues.common.waiting.seconds, None);
}

#[rstest]
#[case::a_field_is_missing(json!({"owner": "ada"}), &["/page required"])]
#[case::rules_of_the_fields(
    json!({"owner": "ada", "page": 101, "seconds": -1}),
    &["/page max", "/seconds min"]
)]
#[case::rules_of_both_records(
    json!({"page": 5, "lastPage": 4}),
    &[" at_least_one", " ordered"]
)]
#[case::the_member_is_no_key(
    json!({"owner": "ada", "paging": {"page": 1}}),
    &["/page required"]
)]
fn the_server_checks_the_fields_as_its_own(#[case] wire: Value, #[case] expected: &[&str]) {
    assert_eq!(violations::<ListIssues>(wire), expected);
}

#[test]
fn the_form_shows_the_fields_in_the_place_of_the_member() {
    let form = form::<ListIssues>();
    let fields = &form["root"]["fields"];
    let keys: Vec<_> = fields
        .as_array()
        .unwrap()
        .iter()
        .map(|field| field["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        ["owner", "page", "lastPage", "team", "note", "seconds"]
    );
    assert_eq!(fields[1]["group"], "Pages");
    assert_eq!(fields[2]["visible"]["when"]["path"], "/page");
    let paths: Vec<_> = form["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| rule["condition"]["paths"].clone())
        .collect();
    assert_eq!(
        paths,
        [json!(["/page", "/lastPage"]), json!(["/owner", "/team"])]
    );
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Report {
    lists: Vec<ListIssues>,
}

#[test]
fn a_list_of_such_records_moves_every_reference() {
    let form = form::<Report>();
    let row = &form["root"]["fields"][0]["input"]["item"];
    assert_eq!(
        row["input"]["fields"][2]["visible"]["when"]["path"],
        "/lists/*/page"
    );
    assert_eq!(
        violations::<Report>(json!({"lists": [{"page": 5, "lastPage": 4, "team": "core"}]})),
        ["/lists/0 ordered"]
    );
}

#[derive(Schema)]
#[schema(reserved("cursor"))]
#[expect(dead_code, reason = "only the schema is read")]
struct Window {
    #[property(validate(range(1..)))]
    size: u32,
    #[property(display(visible_when(gt(field(size), 10))))]
    unit: Option<String>,
}

#[derive(Schema)]
#[schema(reserved("cursor"))]
#[expect(dead_code, reason = "only the schema is read")]
struct Shared {
    name: String,
    #[serde(flatten)]
    window: Window,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct WrittenOut {
    name: String,
    #[property(validate(range(1..)))]
    size: u32,
    #[property(display(visible_when(gt(field(size), 10))))]
    unit: Option<String>,
}

#[test]
fn moving_fields_into_a_flattened_struct_does_not_change_the_schema() {
    assert_eq!(
        schema_of::<Shared>().unwrap().root_shape(),
        schema_of::<WrittenOut>().unwrap().root_shape()
    );
}

struct Channels;

impl OptionSource for Channels {
    type Access = ();
    const KEY: &'static str = "test.flattened_channels";

    async fn load(context: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        Ok(vec![SelectOption::new(context.values.to_json(), "Seen")].into())
    }
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Target {
    workspace: String,
    #[property(options(source = Channels, depends_on(workspace)))]
    channel: String,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Message {
    text: String,
    #[serde(flatten)]
    target: Target,
}

#[tokio::test]
async fn an_option_source_reads_the_fields_next_to_it() {
    let schema = schema_of::<Message>().unwrap();
    let request = SourceRequest::new("/channel", json!({"text": "hi", "workspace": "acme"}));
    let page = schema
        .load_field_options(&loaders_of::<Message>(), request)
        .await
        .unwrap();
    assert_eq!(page.items[0].value, json!({"workspace": "acme"}));
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct Token(String);

impl SecretInput for Token {}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Login {
    user: String,
    #[property(input(secret))]
    token: Token,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Signed {
    #[serde(flatten)]
    login: Login,
}

#[test]
fn a_secret_is_not_flattened() {
    let report = schema_of::<Signed>().unwrap_err();
    assert_eq!(found_in(&report), [" derive.flattened_secret"]);
}

#[derive(Schema, Deserialize)]
struct Connection {
    #[property(input(secret))]
    token: Token,
    #[serde(flatten)]
    paging: Paging,
}

#[test]
fn a_secret_next_to_flattened_fields_is_read() {
    let schema = schema_of::<Connection>().unwrap();
    let connection: Connection = schema
        .validate(
            schema
                .values_from_wire(json!({"token": "hunter2", "page": 3}))
                .unwrap(),
        )
        .unwrap()
        .resolve_data()
        .unwrap()
        .into_typed_exposing_secrets()
        .unwrap();
    assert_eq!(connection.token.0, "hunter2");
    assert_eq!(connection.paging.page, 3);
}
