//! `fields(source = ..)`: a record whose fields a source describes at run time.

use std::collections::BTreeMap;

use nebula_schema::{
    AuthoredValue, FieldKey, FieldSource, FormField, HasSchema, LoaderContext, LoaderRegistry,
    LoaderResult, OptionSource, Property, PropertyTypeContract, Schema, SchemaDirection,
    SelectOption, SourceField, SourceRequest, ValidSchema, ValidationError, field_key, loaders_of,
};
use pretty_assertions::assert_eq;
use rstest::rstest;
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// The columns of the table that the form holds.
struct Columns;

impl FieldSource for Columns {
    const KEY: &'static str = "test.columns";

    async fn load(context: LoaderContext) -> Result<Vec<SourceField>, ValidationError> {
        let table = context
            .values
            .get("table")
            .and_then(AuthoredValue::as_str)
            .unwrap_or("none")
            .to_owned();
        Ok(vec![
            SourceField::new(format!("№ {table}/id"), |key| {
                Property::integer(key).required()
            }),
            SourceField::new("Comment", |key| {
                Property::string(key).label("Free text").max_length(20)
            }),
        ])
    }
}

#[derive(Schema, Deserialize)]
#[expect(dead_code, reason = "only the schema is read")]
struct Insert {
    table: String,
    #[property(
        display(label = "Row"),
        fields(source = Columns, depends_on(table))
    )]
    row: Map<String, Value>,
}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Batch {
    target: Insert,
    #[property(fields(source = Columns))]
    defaults: Option<BTreeMap<String, String>>,
}

async fn fields_of(
    schema: &ValidSchema,
    registry: &LoaderRegistry,
    request: SourceRequest,
) -> Result<Vec<Value>, ValidationError> {
    let fields = schema.load_record_fields(registry, request).await?;
    Ok(fields
        .iter()
        .map(|field: &FormField| serde_json::to_value(field).expect("a form field is JSON"))
        .collect())
}

#[tokio::test]
async fn a_form_gets_the_fields_of_a_record_wherever_it_is_embedded() {
    let schema = Batch::schema().unwrap();
    let form = serde_json::to_value(schema.form().unwrap()).unwrap();
    assert_eq!(
        form["root"]["fields"][0]["input"]["fields"][1]["input"],
        json!({
            "type": "dynamic",
            "source": {"loader": "test.columns", "depends_on": ["/target/table"]}
        })
    );

    let request = SourceRequest::new("/target/row", json!({"target": {"table": "orders"}}));
    let fields = fields_of(&schema, &loaders_of::<Batch>(), request)
        .await
        .unwrap();

    assert_eq!(fields[0]["key"], "№ orders/id", "a name may be any text");
    assert_eq!(
        fields[0]["label"], "№ orders/id",
        "the name stands in for a label"
    );
    assert_eq!(fields[0]["required"], "always");
    assert_eq!(fields[0]["input"]["type"], "number");
    assert_eq!(fields[1]["key"], "Comment");
    assert_eq!(fields[1]["label"], "Free text");
    assert_eq!(fields[1]["constraints"], json!({"max_length": 20}));
}

#[tokio::test]
async fn a_literal_owner_gets_fields_without_expressions() {
    let schema = Batch::schema().unwrap();
    let registry = loaders_of::<Batch>();
    let request = || SourceRequest::new("/defaults", json!({}));

    let fields = fields_of(&schema, &registry, request()).await.unwrap();
    assert_eq!(fields[1]["expression"], "allowed");
    let fields = fields_of(&schema, &registry, request().literal_only())
        .await
        .unwrap();
    assert_eq!(fields[1]["expression"], "forbidden");
}

#[test]
fn a_record_is_an_object_of_any_keys() {
    let schema = Insert::schema().unwrap();
    let codes = |row: Value| {
        let input = json!({"table": "orders", "row": row});
        match schema.validate(AuthoredValue::from_template_json(input).unwrap()) {
            Ok(_) => Vec::new(),
            Err(report) => report
                .errors()
                .map(|error| (error.code().to_owned(), error.path().to_string()))
                .collect(),
        }
    };

    assert_eq!(
        codes(json!({"№ 1/id": 5, "Comment": "{{ $json.text }}"})),
        []
    );
    assert_eq!(codes(json!("{{ $json.row }}")), [], "the whole row at once");
    assert_eq!(codes(json!({"no such column": null})), []);
    assert_eq!(
        codes(json!("text")),
        [("type_mismatch".to_owned(), "/row".to_owned())]
    );
    #[cfg(feature = "schemars")]
    assert_eq!(
        schema.json_schema().unwrap().as_value()["properties"]["row"]["x-nebula-field-kind"],
        "dynamic"
    );
}

#[test]
fn a_record_without_a_loader_keeps_taking_any_value() {
    let stored: ValidSchema = serde_json::from_value(json!({
        "policy_version": 2,
        "fields": [{"type": "dynamic", "key": "data", "depends_on": [], "loader": null}]
    }))
    .unwrap();
    assert!(
        stored
            .validate(AuthoredValue::from_data(json!({"data": "text"})).unwrap())
            .is_ok(),
        "definitions stored before `json` existed use `dynamic` for it"
    );
}

/// Lists something; it exists to share a key with [`Columns`].
struct SameKey;

impl OptionSource for SameKey {
    const KEY: &'static str = Columns::KEY;

    async fn load(_: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        Ok(vec![].into())
    }
}

/// Another source of fields under the key of [`Columns`].
struct Impostor;

impl FieldSource for Impostor {
    const KEY: &'static str = Columns::KEY;

    async fn load(_: LoaderContext) -> Result<Vec<SourceField>, ValidationError> {
        Ok(vec![])
    }
}

#[test]
fn admission_proves_that_every_record_has_its_source() {
    let schema = Insert::schema().unwrap();
    let code = |registry: &LoaderRegistry| {
        let report = schema.check_loaders(registry).unwrap_err();
        report.errors().next().unwrap().code().to_owned()
    };

    schema.check_loaders(&loaders_of::<Insert>()).unwrap();

    let mut registry = LoaderRegistry::new();
    registry.add_option_source::<SameKey>();
    assert_eq!(
        code(&registry),
        "loader.not_registered",
        "a source of options cannot describe a record"
    );
    registry.add_field_source::<Columns>();
    schema.check_loaders(&registry).unwrap();
    registry.add_field_source::<Impostor>();
    assert_eq!(code(&registry), "loader.duplicate_key");
}

fn column<P: Into<Property>>(property: impl FnOnce(FieldKey) -> P) -> Vec<SourceField> {
    vec![SourceField::new("private-column", property)]
}

#[rstest]
#[case::no_name(vec![SourceField::new("", Property::string)])]
#[case::one_name_twice([column(Property::string), column(Property::integer)].concat())]
#[case::secret(column(|key| Property::object(key).property(Property::secret(field_key!("token")))))]
#[case::source_of_its_own(column(|key| Property::dynamic(key).loader("other")))]
#[case::condition(column(|key|
    Property::object(key)
        .property(Property::boolean(field_key!("on")))
        .property(Property::string(field_key!("text")).visible_when(
            nebula_schema::Rule::predicate(nebula_schema::Predicate::eq("on", json!(true)).unwrap()).unwrap()
        ))
))]
#[case::invalid_declaration(column(|key| Property::string(key).min_length(5).max_length(2)))]
#[tokio::test]
async fn fields_a_form_cannot_offer_fail_without_naming_them(#[case] fields: Vec<SourceField>) {
    let schema = Insert::schema().unwrap();
    let registry = LoaderRegistry::new().register_record(Columns::KEY, move |_| {
        let fields = fields.clone();
        async { Ok(fields.into()) }
    });

    let error = fields_of(&schema, &registry, SourceRequest::new("/row", json!({})))
        .await
        .unwrap_err();

    assert_eq!(error.code(), "loader.failed");
    assert!(!format!("{error} {error:?}").contains("private-column"));
}

#[tokio::test]
async fn a_page_of_fields_is_not_taken_for_the_whole_record() {
    let schema = Insert::schema().unwrap();
    let registry = LoaderRegistry::new().register_record(Columns::KEY, |_| async {
        Ok(LoaderResult::page(column(Property::string), "more"))
    });
    let error = fields_of(&schema, &registry, SourceRequest::new("/row", json!({})))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "loader.failed");
}

#[test]
fn forbidding_expressions_on_the_record_covers_every_value_in_it() {
    let schema = Schema::builder()
        .property(
            Property::dynamic(field_key!("row"))
                .source::<Columns>()
                .no_expression(),
        )
        .build()
        .unwrap();
    let input = json!({"row": {"any": [{"name": "{{ $json.x }}"}]}});
    let error = schema
        .validate(AuthoredValue::from_template_json(input).unwrap())
        .unwrap_err();
    let error = error.errors().next().unwrap();
    assert_eq!(error.code(), "expression.forbidden");
    assert_eq!(error.path().to_string(), "/row/any/0/name");
}

#[tokio::test]
async fn options_and_fields_are_not_interchangeable() {
    let schema = Insert::schema().unwrap();
    let registry = loaders_of::<Insert>();

    let error = schema
        .load_field_options(&registry, SourceRequest::new("/row", json!({})))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "field.type_mismatch");
    let error = schema
        .load_record_fields(&registry, SourceRequest::new("/table", json!({})))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "field.type_mismatch");
}

#[test]
fn the_definition_graph_keeps_the_open_record_and_its_source() {
    let graph = <Insert as PropertyTypeContract>::definition(SchemaDirection::Input).unwrap();
    let graph = serde_json::to_value(graph.to_document())
        .unwrap()
        .to_string();
    assert!(graph.contains(r#""loader":"test.columns""#), "{graph}");
    assert!(
        graph.contains(r#""additional_properties":{"typed""#),
        "{graph}"
    );
}
