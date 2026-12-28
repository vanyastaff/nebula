//! Fields that take a saved component: what may stand there, how a typed value
//! gets it, and what every view of the values and of the schema says about it.

use nebula_schema::{
    Assignability, AuthoredValue, ComponentRef, Declared, Expression, FieldKey, FormInput,
    HasSchema, InputSchema, OutputSchema, Property, Rule, Schema, SchemaIncompat, UseTarget,
    ValidSchema, ValidValues, ValidationReport, ValuePath, ValueTree, WithheldReason,
    explain_assignable, explain_field_assignable, explain_root_field_assignable, field_key,
};
use nebula_validator::{Predicate, foundation::FieldPath};
use pretty_assertions::assert_eq;
use serde::Deserialize;
use serde_json::{Value, json};

const DATABASE: UseTarget = UseTarget::component("postgres.database");

/// A typed place, as a crate with component types defines it.
macro_rules! place {
    ($name:ident, $takes:expr) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
        #[serde(transparent)]
        struct $name(ComponentRef);

        impl HasSchema for $name {
            const TAKES: Option<UseTarget> = Some($takes);

            fn schema() -> Result<ValidSchema, ValidationReport> {
                unreachable!("a member of this type is built from `TAKES`")
            }
        }
    };
}

place!(Database, DATABASE);
place!(Signer, UseTarget::ability("http.sign", 1));

fn database(id: &str) -> ComponentRef {
    ComponentRef::new(id, "postgres.database")
}

fn at(pointer: &str) -> ValuePath {
    ValuePath::from_pointer(pointer).expect("pointer")
}

/// `data` with components chosen at some places, which `data` leaves `null`.
fn chosen(data: Value, choices: &[(&str, ComponentRef)]) -> AuthoredValue {
    let mut values = AuthoredValue::from_template_json(data).expect("authored data");
    for (place, component) in choices {
        *values
            .get_path_mut(&at(place))
            .expect("a place in the data") = ValueTree::Use(component.clone());
    }
    values
}

fn admit<T: HasSchema>(values: AuthoredValue) -> Result<ValidValues, ValidationReport> {
    T::schema().expect("schema").validate(values)
}

fn codes(report: &ValidationReport) -> Vec<(String, String)> {
    let mut codes: Vec<_> = report
        .errors()
        .map(|error| (error.path().to_string(), error.code().to_owned()))
        .collect();
    codes.sort();
    codes
}

fn refused<T: HasSchema>(values: AuthoredValue) -> Vec<(String, String)> {
    codes(&admit::<T>(values).expect_err("the values must be refused"))
}

#[derive(Debug, PartialEq, Schema, Deserialize)]
struct Query {
    /// Where to run it.
    #[property(display(label = "Database"))]
    db: Database,
    text: String,
    signer: Option<Signer>,
}

#[derive(Debug, PartialEq, Schema, Deserialize)]
struct Copy {
    from: Side,
    targets: Vec<Side>,
    fallbacks: Vec<Database>,
    login: Login,
}

#[derive(Debug, PartialEq, Schema, Deserialize)]
struct Side {
    db: Database,
    table: String,
}

#[derive(Debug, PartialEq, Schema, Deserialize)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
enum Login {
    None,
    Signed(Signed),
}

#[derive(Debug, PartialEq, Schema, Deserialize)]
struct Signed {
    by: Signer,
}

// ── choosing ─────────────────────────────────────────────────────────────────

#[test]
fn a_typed_value_gets_the_chosen_component() {
    let values = chosen(
        json!({"db": null, "text": "select 1"}),
        &[("/db", database("n2"))],
    );
    let query: Query = admit::<Query>(values)
        .expect("valid")
        .resolve_data()
        .expect("complete")
        .into_typed()
        .expect("typed");
    assert_eq!(
        query,
        Query {
            db: Database(database("n2")),
            text: "select 1".to_owned(),
            signer: None,
        }
    );
}

#[test]
fn a_component_is_chosen_at_any_depth() {
    let signer = ComponentRef::new("n9", "aws.login");
    let values = chosen(
        json!({
            "from": {"db": null, "table": "a"},
            "targets": [{"db": null, "table": "b"}, {"db": null, "table": "c"}],
            "fallbacks": [null, null],
            "login": {"mode": "signed", "value": {"by": null}},
        }),
        &[
            ("/from/db", database("n1")),
            ("/targets/0/db", database("n2")),
            ("/targets/1/db", database("n3")),
            ("/fallbacks/0", database("n4")),
            ("/fallbacks/1", database("n5")),
            ("/login/value/by", signer.clone()),
        ],
    );
    let values = admit::<Copy>(values).expect("valid");

    let mut uses: Vec<_> = values
        .uses()
        .into_iter()
        .map(|(place, takes, chosen)| (chosen.id(), place.to_string(), takes.to_string()))
        .collect();
    uses.sort();
    let expected = [
        ("n1", "/from/db", "postgres.database"),
        ("n2", "/targets/0/db", "postgres.database"),
        ("n3", "/targets/1/db", "postgres.database"),
        ("n4", "/fallbacks/0", "postgres.database"),
        ("n5", "/fallbacks/1", "postgres.database"),
        ("n9", "/login/value/by", "http.sign@1"),
    ]
    .map(|(id, place, takes)| (id, place.to_owned(), takes.to_owned()));
    assert_eq!(uses, expected);

    let copy: Copy = values.resolve_data().unwrap().into_typed().expect("typed");
    assert_eq!(copy.targets[1].db, Database(database("n3")));
    assert_eq!(copy.fallbacks[1], Database(database("n5")));
    assert_eq!(copy.login, Login::Signed(Signed { by: Signer(signer) }));
}

#[test]
fn a_flattened_record_gets_its_component() {
    #[derive(Debug, PartialEq, Schema, Deserialize)]
    struct Outer {
        #[serde(flatten)]
        side: Side,
        limit: u32,
    }

    let values = chosen(
        json!({"db": null, "table": "a", "limit": 3}),
        &[("/db", database("n1"))],
    );
    let outer: Outer = admit::<Outer>(values)
        .expect("valid")
        .resolve_data()
        .unwrap()
        .into_typed()
        .expect("typed");
    assert_eq!(outer.side.db, Database(database("n1")));
}

#[test]
fn a_required_component_must_be_chosen() {
    for data in [json!({"text": "x"}), json!({"db": null, "text": "x"})] {
        let values = AuthoredValue::from_data(data).unwrap();
        assert_eq!(
            refused::<Query>(values),
            [("/db".to_owned(), "required".to_owned())]
        );
    }
}

#[test]
fn an_optional_component_may_be_missing() {
    let values = chosen(json!({"db": null, "text": "x"}), &[("/db", database("n2"))]);
    assert_eq!(admit::<Query>(values).expect("valid").uses().len(), 1);
}

#[test]
fn a_component_of_another_type_is_refused() {
    let values = chosen(
        json!({"db": null, "text": "x"}),
        &[("/db", ComponentRef::new("n2", "redis.server"))],
    );
    let report = admit::<Query>(values).expect_err("another type");
    assert_eq!(
        codes(&report),
        [("/db".to_owned(), "use.other_component".to_owned())]
    );
    let message = report.errors().next().unwrap().to_string();
    assert!(message.contains("postgres.database"), "{message}");
    assert!(message.contains("redis.server"), "{message}");
}

#[test]
fn only_the_registry_knows_who_offers_an_ability() {
    let values = chosen(
        json!({"db": null, "text": "x", "signer": null}),
        &[
            ("/db", database("n2")),
            ("/signer", ComponentRef::new("n3", "anything.at_all")),
        ],
    );
    let values = admit::<Query>(values).expect("the schema cannot tell");
    let (place, takes, chosen) = values.uses().pop().expect("the signer");
    assert_eq!(place, at("/signer"));
    assert_eq!(*takes, UseTarget::ability("http.sign", 1));
    assert_eq!(chosen.of(), "anything.at_all");
}

// ── what is not a choice ─────────────────────────────────────────────────────

#[test]
fn data_never_names_a_component() {
    for value in [
        json!("n2"),
        json!(7),
        json!({"id": "n2", "of": "postgres.database"}),
        json!(["n2"]),
    ] {
        let values = AuthoredValue::from_data(json!({"db": value, "text": "x"})).unwrap();
        assert_eq!(
            refused::<Query>(values),
            [("/db".to_owned(), "use.value_given".to_owned())]
        );
    }
}

#[test]
fn no_expression_computes_a_component() {
    let mut values = AuthoredValue::from_data(json!({"text": "x"})).unwrap();
    let program = AuthoredValue::Expression(Expression::new("$node.a.db"));
    values.insert("db", program).unwrap();
    assert_eq!(
        refused::<Query>(values),
        [("/db".to_owned(), "expression.forbidden".to_owned())]
    );
}

#[test]
fn a_hand_written_definition_cannot_permit_an_expression() {
    let schema = Schema::builder()
        .property(Property::use_of(field_key!("db"), DATABASE))
        .build()
        .expect("schema");
    let mut wire = serde_json::to_value(&schema).unwrap();
    let text = wire.to_string().replace("\"forbidden\"", "\"allowed\"");
    wire = serde_json::from_str(&text).unwrap();
    let schema: ValidSchema = serde_json::from_value(wire).expect("definition");
    let mut values = AuthoredValue::object();
    let program = AuthoredValue::Expression(Expression::new("$node.a.db"));
    values.insert("db", program).unwrap();
    let report = schema.validate(values).expect_err("refused");
    assert_eq!(
        codes(&report),
        [("/db".to_owned(), "expression.forbidden".to_owned())]
    );
}

#[test]
fn another_node_does_not_supply_a_component() {
    let values = AuthoredValue::from_data(json!({"db": null, "text": "x"})).unwrap();
    let report = Query::schema()
        .unwrap()
        .validate_partial(values, &[at("/db")])
        .expect_err("refused");
    assert_eq!(
        codes(&report),
        [("/db".to_owned(), "use.value_given".to_owned())]
    );
}

#[tokio::test]
async fn a_computed_group_brings_no_component() {
    #[derive(Debug, Schema, Deserialize)]
    #[expect(dead_code, reason = "only the derived schema is inspected")]
    struct Outer {
        side: Side,
    }

    for (computed, code) in [
        (json!({"db": "n1", "table": "a"}), "use.value_given"),
        (json!({"table": "a"}), "required"),
    ] {
        let mut values = AuthoredValue::object();
        let program = AuthoredValue::Expression(Expression::new("$node.a"));
        values.insert("side", program).unwrap();
        let values = admit::<Outer>(values).expect("the group may be computed");
        let report = values.resolve(&Fixed(computed)).await.expect_err("refused");
        assert_eq!(codes(&report), [("/side/db".to_owned(), code.to_owned())]);
    }
}

struct Fixed(Value);

impl nebula_schema::ExpressionContext for Fixed {
    fn evaluate<'a>(
        &'a self,
        _: &'a nebula_schema::CompiledProgram,
    ) -> nebula_schema::EvalFuture<'a> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}

#[test]
fn a_component_has_no_place_in_plain_data() {
    #[derive(Schema)]
    #[expect(dead_code, reason = "only the derived schema is inspected")]
    struct Plain {
        text: Option<String>,
        any: Option<Value>,
    }

    for data in [
        json!({"text": null}),
        json!({"any": null}),
        json!({"other": null}),
    ] {
        let place = format!("/{}", data.as_object().unwrap().keys().next().unwrap());
        let values = chosen(data, &[(&place, database("n1"))]);
        assert_eq!(
            refused::<Plain>(values),
            [(place, "use.no_place".to_owned())]
        );
    }
}

// ── views of the values ──────────────────────────────────────────────────────

#[test]
fn a_choice_does_not_show_in_data() {
    let values = admit::<Query>(chosen(
        json!({"db": null, "text": "x"}),
        &[("/db", database("PRIVATE_ID"))],
    ))
    .expect("valid");
    assert_eq!(values.to_wire_json(), json!({"text": "x"}));
    let resolved = values.resolve_data().unwrap();
    assert_eq!(resolved.to_wire_json(), json!({"text": "x"}));
    assert_eq!(resolved.into_json(), json!({"db": null, "text": "x"}));
}

#[test]
fn a_tree_with_a_choice_does_not_serialize() {
    let values = chosen(json!({"db": null}), &[("/db", database("PRIVATE_ID"))]);
    let error = serde_json::to_string(&values).expect_err("refused");
    assert!(!error.to_string().contains("PRIVATE_ID"), "{error}");
}

#[test]
fn another_choice_is_another_content() {
    let id = |choice: Option<ComponentRef>| {
        let choice = choice.map(|choice| ("/db", choice));
        chosen(json!({"db": null}), choice.as_slice())
            .content_id()
            .expect("content id")
    };
    let ids = [
        id(None),
        id(Some(database("n1"))),
        id(Some(database("n2"))),
        id(Some(ComponentRef::new("n1", "redis.server"))),
    ];
    for (index, one) in ids.iter().enumerate() {
        assert!(!ids[index + 1..].contains(one), "{index}");
    }
}

#[test]
fn a_token_left_from_before_the_field_took_a_component_is_withheld() {
    let shown = Query::schema()
        .unwrap()
        .disclose(json!({"db": "PRIVATE_TOKEN", "text": "x", "signer": null}));
    assert_eq!(shown.data, json!({"text": "x", "signer": null}));
    assert_eq!(shown.withheld.len(), 1);
    assert_eq!(shown.withheld[0].path, at("/db"));
    assert_eq!(shown.withheld[0].reason, WithheldReason::Undeclared);
}

// ── conditions ───────────────────────────────────────────────────────────────

fn either(rule: Rule) -> Result<ValidSchema, ValidationReport> {
    Schema::builder()
        .property(Property::use_of(field_key!("db"), DATABASE))
        .property(Property::string(field_key!("url")))
        .property(Property::string(field_key!("table")).required_when(rule))
        .build()
}

#[test]
fn a_rule_may_ask_whether_a_component_is_chosen() {
    let schema =
        either(Rule::predicate(Predicate::Set(FieldPath::single("db"))).unwrap()).expect("schema");
    let url = AuthoredValue::from_data(json!({"url": "postgres://"})).unwrap();
    let _ = schema.validate(url).expect("no component, no table");
    let report = schema
        .validate(chosen(json!({"db": null}), &[("/db", database("n1"))]))
        .expect_err("a component needs a table");
    assert_eq!(
        codes(&report),
        [("/table".to_owned(), "required".to_owned())]
    );
}

#[test]
fn a_rule_may_not_ask_which_component_is_chosen() {
    let compared = Predicate::Eq(FieldPath::single("db"), json!("n1"));
    let report = either(Rule::predicate(compared).unwrap()).expect_err("refused");
    assert_eq!(
        codes(&report),
        [("/table".to_owned(), "rule.impossible_value".to_owned())]
    );
}

// ── the schema ───────────────────────────────────────────────────────────────

#[test]
fn a_field_must_say_what_it_takes() {
    let bare = Property::use_of(field_key!("db"), UseTarget::component(" "));
    let list = Property::list(field_key!("rows")).item(bare.clone());
    for field in [bare.into_property(), list.into_property()] {
        let place = format!("/{}", field.key());
        let report = Schema::builder()
            .property(field)
            .build()
            .expect_err("refused");
        assert_eq!(codes(&report), [(place, "use.no_target".to_owned())]);
    }
}

#[test]
fn a_component_has_no_default() {
    let field = Property::use_of(field_key!("db"), DATABASE).default(json!("n1"));
    let report = Schema::builder()
        .property(field)
        .build()
        .expect_err("refused");
    assert_eq!(
        codes(&report),
        [("/db".to_owned(), "default.type_mismatch".to_owned())]
    );
}

#[test]
fn the_definition_survives_its_wire_format() {
    let schema = Copy::schema().unwrap();
    let wire = serde_json::to_value(&schema).unwrap();
    let field = &wire["fields"][0]["fields"][0];
    assert_eq!(field["type"], "use");
    assert_eq!(
        field["takes"],
        json!({"kind": "component", "key": "postgres.database"})
    );
    let read: ValidSchema = serde_json::from_value(wire).expect("definition");
    assert_eq!(read, schema);
}

#[test]
fn the_form_says_what_fits() {
    let form = serde_json::to_value(Query::schema().unwrap().form().unwrap()).unwrap();
    let fields = &form["root"]["fields"];
    assert_eq!(fields[0]["label"], "Database");
    assert_eq!(fields[0]["required"], "always");
    assert_eq!(fields[0]["expression"], "forbidden");
    assert_eq!(
        fields[0]["input"],
        json!({"type": "use", "takes": {"kind": "component", "key": "postgres.database"}})
    );
    assert_eq!(
        fields[2]["input"],
        json!({"type": "use", "takes": {"kind": "ability", "key": "http.sign", "version": 1}})
    );
    let input: FormInput = serde_json::from_value(fields[0]["input"].clone()).unwrap();
    assert_eq!(input, FormInput::Use { takes: DATABASE });
}

#[test]
#[cfg(feature = "schemars")]
fn the_json_schema_describes_data_without_the_choice() {
    let exported = Copy::schema()
        .unwrap()
        .json_schema()
        .expect("export")
        .to_value();
    let db = &exported["properties"]["from"]["anyOf"][0]["properties"]["db"];
    assert_eq!(db["type"], "null");
    assert_eq!(
        db["x-nebula-use"],
        json!({"kind": "component", "key": "postgres.database"})
    );
    assert_eq!(db["x-nebula-required-mode"], "always");

    let validator = jsonschema::draft202012::new(&exported).expect("a valid document");
    let data = |db: Value| {
        json!({
            "from": {"db": db, "table": "a"},
            "targets": [{"table": "b"}],
            "fallbacks": [null],
            "login": {"mode": "signed", "value": {"by": null}},
        })
    };
    assert!(validator.is_valid(&data(json!(null))));
    assert!(!validator.is_valid(&data(json!("n1"))));
}

#[test]
fn rows_that_differ_in_the_component_are_different_rows() {
    let row = Property::object(field_key!("row"))
        .property(Property::use_of(field_key!("db"), DATABASE))
        .property(Property::string(field_key!("table")));
    let schema = Schema::builder()
        .property(Property::list(field_key!("rows")).item(row).unique())
        .build()
        .expect("schema");
    let data = json!({"rows": [{"db": null, "table": "a"}, {"db": null, "table": "a"}]});
    let rows = |second| {
        chosen(
            data.clone(),
            &[
                ("/rows/0/db", database("n1")),
                ("/rows/1/db", database(second)),
            ],
        )
    };
    let _ = schema.validate(rows("n2")).expect("two databases");
    let report = schema.validate(rows("n1")).expect_err("one database twice");
    assert_eq!(
        codes(&report),
        [("/rows/1".to_owned(), "items.unique".to_owned())]
    );

    #[cfg(feature = "schemars")]
    {
        let exported = schema.json_schema().expect("export").to_value();
        let validator = jsonschema::draft202012::new(&exported).expect("a valid document");
        assert!(validator.is_valid(&data), "the data alone cannot tell");
    }
}

#[test]
fn no_producer_supplies_a_component() {
    let producer = Schema::builder()
        .property(Property::use_of(field_key!("db"), DATABASE))
        .property(Property::string(field_key!("text")).required())
        .build()
        .unwrap();
    let consumer = Query::schema().unwrap();
    let refused = |key: FieldKey| Assignability::No(vec![SchemaIncompat::ChosenComponent { key }]);
    assert_eq!(
        explain_assignable(
            &OutputSchema::new(producer.clone()),
            &InputSchema::new(consumer.clone())
        ),
        refused(field_key!("db"))
    );
    let place = &consumer.properties()[0];
    for leaf in [place, &Property::json(field_key!("any")).into_property()] {
        assert_eq!(
            explain_field_assignable(leaf, place),
            refused(field_key!("db"))
        );
    }
    for root in [producer, ValidSchema::any(), String::schema().unwrap()] {
        assert_eq!(
            explain_root_field_assignable(&OutputSchema::new(root), place),
            refused(field_key!("db"))
        );
    }
}

#[test]
fn an_output_has_no_place_for_a_component() {
    let report = Copy::schema()
        .unwrap()
        .ensure_public_output_domain()
        .expect_err("refused");
    assert_eq!(
        report.errors().next().unwrap().code(),
        "schema.output.protected_domain"
    );
}

#[test]
fn an_upgrade_can_move_a_choice_and_not_write_one() {
    let schema = Copy::schema().unwrap();
    assert_eq!(schema.declares(&at("/from/db")), Declared::Use);
    assert_eq!(schema.declares(&at("/targets/*/db")), Declared::Use);
    assert_eq!(schema.declares(&at("/login/value/by")), Declared::Use);
    assert_eq!(schema.declares(&at("/from/db/id")), Declared::No);

    let written = AuthoredValue::from_data(json!({"db": "n1", "table": "a"})).unwrap();
    assert_eq!(
        schema.undeclared_in(&at("/from"), &written),
        Some((at("/from/db"), Declared::Use))
    );
    let empty = AuthoredValue::from_data(json!({"db": null, "table": "a"})).unwrap();
    assert_eq!(schema.undeclared_in(&at("/from"), &empty), None);
}
