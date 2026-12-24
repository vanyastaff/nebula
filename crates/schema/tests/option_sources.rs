//! `options(source = ..)`: the declaration, its registration with the type, and
//! loading by the address a form knows.

use nebula_schema::{
    AuthoredValue, ExpressionMode, FieldPath, FieldSource, HasSchema, LoaderContext,
    LoaderRegistry, LoaderResult, OptionSource, Property, ScalarKind, Schema, SecretInput,
    SelectOption, SourceAccess, SourceField, SourceGrant, SourceRequest, ValidSchema,
    ValidationError, field_key,
};
use pretty_assertions::assert_eq;
use serde::Deserialize;
use serde_json::{Value, json};

/// Answers with what it was given, so a test can see what reached a loader.
struct Echo;

impl OptionSource for Echo {
    type Access = ();
    const KEY: &'static str = "test.echo";
    const SEARCHABLE: bool = true;

    async fn load(context: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        let seen = json!({
            "values": context.values.to_json(),
            "filter": context.filter,
            "cursor": context.cursor,
        });
        Ok(LoaderResult::page(
            vec![SelectOption::new(seen, "Seen")],
            "next",
        ))
    }
}

struct Regions;

impl OptionSource for Regions {
    type Access = ();
    const KEY: &'static str = "test.regions";

    async fn load(_: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        Ok(vec![SelectOption::new("eu", "Europe")].into())
    }
}

#[derive(Schema, Deserialize)]
#[expect(dead_code, reason = "only the schema is read")]
struct Target {
    workspace: String,
    #[property(
        display(label = "Channel"),
        options(source = Echo, depends_on(workspace))
    )]
    channel: String,
}

#[derive(Schema, Deserialize)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
#[expect(dead_code, reason = "only the schema is read")]
enum Audience {
    Everyone,
    Group {
        region: String,
        #[property(options(source = Echo, depends_on(region)))]
        group: i64,
    },
    Direct(Target),
}

#[derive(Schema, Deserialize)]
#[expect(dead_code, reason = "only the schema is read")]
struct Row {
    #[property(options(source = Regions))]
    region: String,
}

#[derive(Deserialize, zeroize::ZeroizeOnDrop)]
struct ApiToken(String);

impl SecretInput for ApiToken {}

#[derive(Schema)]
#[expect(dead_code, reason = "only the schema is read")]
struct Message {
    channel: Target,
    audience: Audience,
    rows: Vec<Row>,
    #[property(options(source = Regions))]
    regions: Option<Vec<String>>,
    #[property(input(secret))]
    token: Option<ApiToken>,
}

fn loaders<T: HasSchema>() -> LoaderRegistry {
    let mut registry = LoaderRegistry::new();
    T::register_loaders(&mut registry);
    registry
}

async fn seen<T: HasSchema>(field: &str, values: Value) -> Result<Value, ValidationError> {
    let request = SourceRequest::new(field, values);
    T::schema()
        .unwrap()
        .load_field_options(&loaders::<T>(), request)
        .await
        .map(|page| page.items[0].value["values"].clone())
}

fn select<'s>(schema: &'s ValidSchema, path: &str) -> &'s nebula_schema::field::SelectField {
    let property = schema.find_property_by_path(&FieldPath::parse(path).unwrap());
    let Some(Property::Select(select)) = property else {
        panic!("`{path}` is not a select: {property:?}");
    };
    select
}

#[test]
fn the_derive_describes_a_suggestion_list_for_a_plain_value() {
    let schema = Message::schema().unwrap();
    let channel = select(&schema, "channel.channel");
    assert_eq!(channel.loader.as_deref(), Some("test.echo"));
    assert!(channel.searchable, "the source filters");
    assert!(!channel.multiple);
    assert_eq!(channel.expression, ExpressionMode::Allowed);

    let regions = select(&schema, "regions");
    assert!(regions.multiple, "a Vec takes several options");
    assert!(!regions.searchable);
}

#[test]
fn dependencies_follow_the_record_wherever_it_is_embedded() {
    let schema = Message::schema().unwrap();
    let form = serde_json::to_value(schema.form().unwrap()).unwrap();
    let fields = &form["root"]["fields"];
    assert_eq!(
        fields[0]["input"]["fields"][1]["input"]["source"],
        json!({"loader": "test.echo", "depends_on": ["/channel/workspace"]})
    );
    let variants = &fields[1]["input"]["variants"];
    assert_eq!(
        variants[1]["payload"]["input"]["fields"][1]["input"]["source"]["depends_on"],
        json!(["/audience/value/region"])
    );
    assert_eq!(
        variants[2]["payload"]["input"]["fields"][1]["input"]["source"]["depends_on"],
        json!(["/audience/value/workspace"])
    );

    let form = serde_json::to_value(Audience::schema().unwrap().form().unwrap()).unwrap();
    assert_eq!(
        form["root"]["variants"][1]["payload"]["input"]["fields"][1]["input"]["source"]["depends_on"],
        json!(["/value/region"])
    );
}

#[test]
fn the_type_registers_every_source_it_names() {
    let schema = Message::schema().unwrap();
    schema.check_loaders(&loaders::<Message>()).unwrap();

    let report = schema.check_loaders(&loaders::<Row>()).unwrap_err();
    assert!(
        report
            .errors()
            .all(|error| error.code() == "loader.not_registered")
    );
    assert_eq!(report.errors().count(), 3, "one per field that names echo");
}

#[test]
fn two_sources_cannot_share_a_key() {
    struct Impostor;
    impl OptionSource for Impostor {
        type Access = ();
        const KEY: &'static str = Regions::KEY;
        async fn load(_: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
            Ok(Vec::new().into())
        }
    }

    let mut registry = loaders::<Row>();
    registry.add_option_source::<Regions>();
    let schema = Row::schema().unwrap();
    schema.check_loaders(&registry).unwrap();
    registry.add_option_source::<Impostor>();
    let report = schema.check_loaders(&registry).unwrap_err();
    assert_eq!(
        report.errors().next().unwrap().code(),
        "loader.duplicate_key"
    );
}

#[tokio::test]
async fn a_loader_reads_its_neighbours_by_name() {
    let values = json!({
        "channel": {"workspace": "acme", "channel": "C1"},
        "audience": {"mode": "group", "value": {"region": "eu"}},
        "token": "hunter2"
    });
    assert_eq!(
        seen::<Message>("/channel/channel", values.clone())
            .await
            .unwrap(),
        json!({"workspace": "acme"}),
        "nothing but the declared dependency"
    );
    assert_eq!(
        seen::<Message>("/audience/value/group", values)
            .await
            .unwrap(),
        json!({"region": "eu"})
    );
    let direct = json!({"mode": "direct", "value": {"workspace": "acme"}});
    assert_eq!(
        seen::<Audience>("/value/channel", direct).await.unwrap(),
        json!({"workspace": "acme"}),
        "a root enum is addressed in the shape it submits"
    );
}

#[tokio::test]
async fn an_unknown_value_is_left_out() {
    for workspace in [
        json!({}),
        json!({"workspace": {"$expr": "$input.team"}}),
        json!({"workspace": "{{ $input.team }}"}),
    ] {
        assert_eq!(
            seen::<Message>("/channel/channel", json!({"channel": workspace}))
                .await
                .unwrap(),
            json!({}),
        );
    }

    let literal = SourceRequest::new(
        "/channel",
        json!({"workspace": "{{ kept }}", "channel": null}),
    )
    .literal_only();
    let page = Target::schema()
        .unwrap()
        .load_field_options(&loaders::<Target>(), literal)
        .await
        .unwrap();
    assert_eq!(
        page.items[0].value["values"],
        json!({"workspace": "{{ kept }}"})
    );
}

#[tokio::test]
async fn filter_and_cursor_reach_the_loader() {
    let request = SourceRequest::new("/channel", json!({}))
        .with_filter(Some("gen".to_owned()))
        .with_cursor(Some("page-2".to_owned()));
    let page = Target::schema()
        .unwrap()
        .load_field_options(&loaders::<Target>(), request)
        .await
        .unwrap();
    assert_eq!(page.items[0].value["filter"], json!("gen"));
    assert_eq!(page.items[0].value["cursor"], json!("page-2"));
    assert_eq!(page.next_cursor.as_deref(), Some("next"));
}

#[tokio::test]
async fn a_new_list_row_can_load_options_before_it_has_a_value() {
    let page = Message::schema()
        .unwrap()
        .load_field_options(
            &loaders::<Message>(),
            SourceRequest::new("/rows/3/region", json!({})),
        )
        .await
        .unwrap();
    assert_eq!(page.items, vec![SelectOption::new("eu", "Europe")]);
}

#[rstest::rstest]
#[case::not_a_pointer("channel", "field.not_found")]
#[case::root("", "field.not_found")]
#[case::unknown_field("/nope", "field.not_found")]
#[case::below_a_leaf("/channel/channel/x", "field.not_found")]
#[case::row_without_index("/rows/region", "field.not_found")]
#[case::variant_not_chosen("/audience/value/group", "field.not_found")]
#[case::not_a_select("/channel/workspace", "field.type_mismatch")]
#[tokio::test]
async fn a_wrong_address_is_refused(#[case] field: &str, #[case] code: &str) {
    let error = seen::<Message>(field, json!({})).await.unwrap_err();
    assert_eq!(error.code(), code);
}

#[tokio::test]
async fn dependencies_with_one_name_are_told_apart_by_path() {
    let schema = Schema::builder()
        .property(Property::object(field_key!("a")).property(Property::string(field_key!("id"))))
        .property(Property::object(field_key!("b")).property(Property::string(field_key!("id"))))
        .property(
            Property::select(field_key!("pick"))
                .source::<Echo>()
                .depends_on(FieldPath::parse("a.id").unwrap())
                .depends_on(FieldPath::parse("b.id").unwrap()),
        )
        .build()
        .unwrap();
    let mut registry = LoaderRegistry::new();
    registry.add_option_source::<Echo>();
    let request = SourceRequest::new("/pick", json!({"a": {"id": 1}, "b": {"id": 2}}));
    let page = schema.load_field_options(&registry, request).await.unwrap();
    assert_eq!(page.items[0].value["values"], json!({"a.id": 1, "b.id": 2}));
}

#[test]
fn a_loaded_option_list_does_not_decide_what_is_valid() {
    let schema = Schema::builder()
        .property(
            Property::select(field_key!("channel"))
                .source::<Echo>()
                .option("general", "General"),
        )
        .property(Property::select(field_key!("fixed")).option("a", "A"))
        .build()
        .unwrap();
    let check = |values: Value| schema.validate(AuthoredValue::from_data(values).unwrap());
    drop(check(json!({"channel": "C-from-page-7", "fixed": "a"})).unwrap());
    let report = check(json!({"channel": "general", "fixed": "b"})).unwrap_err();
    assert_eq!(report.errors().next().unwrap().code(), "option.invalid");
    let report = check(json!({"channel": ["general"]})).unwrap_err();
    assert_eq!(report.errors().next().unwrap().code(), "type_mismatch");
}

#[test]
fn a_value_outside_the_options_still_has_the_type_of_the_field() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the schema is read")]
    struct Pick {
        #[property(options(source = Regions))]
        name: Option<String>,
        #[property(options(source = Regions))]
        ids: Option<Vec<u32>>,
    }

    let schema = Pick::schema().unwrap();
    let mistakes = |values: Value| {
        let values = AuthoredValue::from_template_json(values).unwrap();
        match schema.validate(values) {
            Ok(_) => Vec::new(),
            Err(report) => report
                .errors()
                .map(|error| (error.code().to_owned(), error.path().to_string()))
                .collect(),
        }
    };
    let mismatch = |path: &str| ("type_mismatch".to_owned(), path.to_owned());

    assert_eq!(mistakes(json!({"name": "any text", "ids": [1, 2]})), []);
    assert_eq!(mistakes(json!({"name": "{{ $json.name }}"})), []);
    assert_eq!(mistakes(json!({"name": {"a": 1}})), [mismatch("/name")]);
    assert_eq!(
        mistakes(json!({"name": 5, "ids": [1, "2", 2.5]})),
        [mismatch("/name"), mismatch("/ids/1"), mismatch("/ids/2")]
    );

    let form = serde_json::to_value(schema.form().unwrap()).unwrap();
    let input = |index: usize| &form["root"]["fields"][index]["input"];
    assert_eq!(input(0)["value_type"], "string");
    assert_eq!(input(1)["value_type"], "integer");

    #[cfg(feature = "schemars")]
    {
        let exported = schema.json_schema().unwrap();
        let ids = &exported.as_value()["properties"]["ids"];
        assert_eq!(
            ids["anyOf"][0]["items"],
            json!({"type": "integer"}),
            "{ids}"
        );
    }
}

#[test]
fn a_declared_option_decides_before_the_value_type() {
    let schema = Schema::builder()
        .property(
            Property::select(field_key!("size"))
                .option("auto", "Automatic")
                .value_type(ScalarKind::Integer),
        )
        .build()
        .unwrap();
    let input = AuthoredValue::from_data(json!({"size": "auto"})).unwrap();
    assert!(schema.validate(input).is_ok());
    let form = serde_json::to_value(schema.form().unwrap()).unwrap();
    assert_eq!(form["root"]["fields"][0]["input"].get("value_type"), None);
}

#[test]
fn a_declared_option_stays_valid_beside_custom_values_of_another_type() {
    let schema = Schema::builder()
        .property(
            Property::select(field_key!("size"))
                .option("auto", "Automatic")
                .option(json!({"unit": "rem"}), "Relative")
                .allow_custom()
                .value_type(ScalarKind::Integer),
        )
        .property(
            Property::select(field_key!("sizes"))
                .option("auto", "Automatic")
                .multiple()
                .allow_custom()
                .value_type(ScalarKind::Integer),
        )
        .build()
        .unwrap();
    #[cfg(feature = "schemars")]
    let documented = jsonschema::validator_for(&schema.json_schema().unwrap().to_value()).unwrap();
    for (data, mistake) in [
        (json!({"size": "auto", "sizes": ["auto", 4]}), None),
        (json!({"size": {"unit": "rem"}}), None),
        (json!({"size": 4}), None),
        (json!({"size": "4"}), Some("/size")),
        (json!({"size": [4]}), Some("/size")),
        (json!({"sizes": [[4]]}), Some("/sizes/0")),
        (json!({"sizes": [4, "4"]}), Some("/sizes/1")),
    ] {
        let input = AuthoredValue::from_data(data.clone()).unwrap();
        let paths = match schema.validate(input) {
            Ok(_) => Vec::new(),
            Err(report) => report
                .errors()
                .map(|error| (error.code().to_owned(), error.path().to_string()))
                .collect(),
        };
        let expected: Vec<_> = mistake
            .map(|path| ("type_mismatch".to_owned(), path.to_owned()))
            .into_iter()
            .collect();
        assert_eq!(paths, expected, "{data}");
        #[cfg(feature = "schemars")]
        assert_eq!(documented.is_valid(&data), mistake.is_none(), "{data}");
    }
}

#[test]
fn a_loader_cannot_depend_on_a_secret() {
    let report = Schema::builder()
        .property(Property::secret(field_key!("token")))
        .property(
            Property::select(field_key!("pick"))
                .source::<Echo>()
                .depends_on(FieldPath::parse("token").unwrap()),
        )
        .build()
        .unwrap_err();
    assert_eq!(
        report.errors().next().unwrap().code(),
        "secret.loader_dependency"
    );
}

#[tokio::test]
async fn a_choice_at_the_root_keeps_its_rows_apart() {
    #[derive(Schema)]
    #[serde(rename_all = "snake_case")]
    #[expect(dead_code, reason = "only the schema is read")]
    enum External {
        Several { rows: Vec<Target> },
    }
    #[derive(Schema)]
    #[serde(tag = "kind", content = "data", rename_all = "snake_case")]
    #[expect(dead_code, reason = "only the schema is read")]
    enum Adjacent {
        Several { rows: Vec<Target> },
    }
    let rows = json!({"rows": [{"workspace": "first"}, {"workspace": "second"}]});
    let external = json!({ "several": rows });
    let adjacent = json!({"kind": "several", "data": rows});
    let second = json!({"workspace": "second"});
    assert_eq!(
        seen::<External>("/several/rows/1/channel", external)
            .await
            .unwrap(),
        second
    );
    assert_eq!(
        seen::<Adjacent>("/data/rows/1/channel", adjacent)
            .await
            .unwrap(),
        second
    );
}

#[tokio::test]
async fn a_dependency_in_a_list_is_read_from_the_same_row() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the schema is read")]
    struct Rows {
        rows: Vec<Target>,
        audiences: Vec<Audience>,
    }
    let form = serde_json::to_value(Rows::schema().unwrap().form().unwrap()).unwrap();
    assert_eq!(
        form["root"]["fields"][0]["input"]["item"]["input"]["fields"][1]["input"]["source"],
        json!({"loader": "test.echo", "depends_on": ["/rows/*/workspace"]})
    );

    let values = json!({
        "rows": [{"workspace": "first"}, {"workspace": "second"}, {}],
        "audiences": [{"mode": "group", "value": {"region": "eu"}}],
    });
    for (field, expected) in [
        ("/rows/0/channel", json!({"workspace": "first"})),
        ("/rows/1/channel", json!({"workspace": "second"})),
        ("/rows/2/channel", json!({})),
        ("/audiences/0/value/group", json!({"region": "eu"})),
    ] {
        assert_eq!(seen::<Rows>(field, values.clone()).await.unwrap(), expected);
    }
}

/// The access of a source that works with an account.
struct Account(&'static str);

impl SourceAccess for Account {
    const CREDENTIAL: Option<&'static str> = Some("test.account");

    fn from_grant(grant: SourceGrant) -> Option<Self> {
        grant.take()
    }
}

struct OwnChannels;

impl OptionSource for OwnChannels {
    type Access = Account;
    const KEY: &'static str = "test.own_channels";

    async fn load(
        context: LoaderContext<Account>,
    ) -> Result<LoaderResult<SelectOption>, ValidationError> {
        Ok(vec![SelectOption::new("C1", context.access.0)].into())
    }
}

struct OwnColumns;

impl FieldSource for OwnColumns {
    type Access = Account;
    const KEY: &'static str = "test.own_columns";

    async fn load(context: LoaderContext<Account>) -> Result<Vec<SourceField>, ValidationError> {
        Ok(vec![SourceField::new(context.access.0, Property::string)])
    }
}

#[derive(Schema, Deserialize)]
#[expect(dead_code, reason = "only the schema is read")]
struct Report {
    #[property(options(source = Regions))]
    region: String,
    to: Vec<Post>,
}

#[derive(Schema, Deserialize)]
#[expect(dead_code, reason = "only the schema is read")]
struct Post {
    #[property(options(source = OwnChannels))]
    channel: String,
    #[property(fields(source = OwnColumns))]
    row: serde_json::Map<String, Value>,
}

#[test]
fn a_source_names_the_credential_it_works_with() {
    let schema = Report::schema().unwrap();

    let form = serde_json::to_value(schema.form().unwrap()).unwrap();
    let fields = &form["root"]["fields"];
    assert_eq!(
        fields[0]["input"]["source"],
        json!({"loader": "test.regions"})
    );
    let row = &fields[1]["input"]["item"]["input"]["fields"];
    for (field, loader) in [(&row[0], OwnChannels::KEY), (&row[1], OwnColumns::KEY)] {
        assert_eq!(
            field["input"]["source"],
            json!({"loader": loader, "credential": "test.account"})
        );
    }

    let recorded: ValidSchema =
        serde_json::from_value(serde_json::to_value(&schema).unwrap()).unwrap();
    assert_eq!(recorded, schema, "a stored schema keeps the credential");

    schema
        .check_source_credentials(["test.other", "test.account"])
        .unwrap();
    for (slots, code) in [
        (&["test.other"][..], "loader.no_credential_slot"),
        (
            &["test.account", "test.account"],
            "loader.ambiguous_credential_slot",
        ),
    ] {
        let report = schema
            .check_source_credentials(slots.iter().copied())
            .unwrap_err();
        assert_eq!(report.errors().count(), 2, "one per source");
        assert!(report.errors().all(|error| error.code() == code));
    }
}

#[tokio::test]
async fn a_source_loads_only_with_what_it_needs() {
    let schema = Report::schema().unwrap();
    let loaders = loaders::<Report>();
    let request = |field: &str| SourceRequest::new(field, json!({}));

    let channel = request("/to/0/channel");
    assert_eq!(
        schema.source_credential(&channel).unwrap(),
        Some("test.account")
    );
    assert_eq!(schema.source_credential(&request("/region")).unwrap(), None);

    let granted = channel.with_grant(SourceGrant::new(Account("team")));
    let page = schema.load_field_options(&loaders, granted).await.unwrap();
    assert_eq!(page.items[0].label, "team");
    let granted = request("/to/0/row").with_grant(SourceGrant::new(Account("team")));
    let fields = schema.load_record_fields(&loaders, granted).await.unwrap();
    assert_eq!(fields[0].key, "team");

    for grant in [SourceGrant::default(), SourceGrant::new("team")] {
        let request = request("/to/0/channel").with_grant(grant);
        let refused = schema.load_field_options(&loaders, request).await;
        assert_eq!(refused.unwrap_err().code(), "loader.failed");
    }
}

/// Has more channels than one page and looks a chosen one up by its value.
struct Paged;

impl OptionSource for Paged {
    type Access = ();
    const KEY: &'static str = "test.paged";

    async fn load(context: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        assert!(context.chosen.is_empty(), "these are looked up");
        Ok(LoaderResult::page(
            vec![SelectOption::new("C1", "general")],
            "2",
        ))
    }

    async fn find_chosen(
        context: LoaderContext,
    ) -> Result<LoaderResult<SelectOption>, ValidationError> {
        assert_eq!((context.filter, context.cursor), (None, None));
        let found = |id: Value| SelectOption::new(id.clone(), format!("name of {id}"));
        let mut options: Vec<_> = context.chosen.into_iter().map(found).collect();
        options.push(SelectOption::new("C9", "not asked for"));
        Ok(options.into())
    }
}

#[derive(Schema, Deserialize)]
#[expect(dead_code, reason = "only the schema is read")]
struct Subscription {
    #[property(options(source = Regions))]
    region: String,
    #[property(options(source = Paged))]
    channels: Vec<String>,
}

#[tokio::test]
async fn chosen_values_get_their_options_instead_of_a_page() {
    let schema = Subscription::schema().unwrap();
    let loaders = loaders::<Subscription>();
    let ask = async |field: &str, chosen: Value| {
        let request = SourceRequest::new(field, json!({}))
            .with_filter(Some("gen".to_owned()))
            .with_cursor(Some("2".to_owned()))
            .with_chosen(serde_json::from_value(chosen).unwrap());
        schema.load_field_options(&loaders, request).await
    };

    let page = ask("/channels", json!(["C7", "C8"])).await.unwrap();
    let labels: Vec<_> = page.items.iter().map(|option| &*option.label).collect();
    assert_eq!(labels, [r#"name of "C7""#, r#"name of "C8""#]);

    let listed = ask("/region", json!(["eu", "gone"])).await.unwrap();
    assert_eq!(listed.items, [SelectOption::new("eu", "Europe")]);

    let refused = ask("/region", json!(vec!["eu"; 101])).await.unwrap_err();
    assert_eq!(refused.code(), "loader.too_many_chosen");
}
