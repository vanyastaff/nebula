use nebula_action::testing::TestContextBuilder;
use nebula_core::id::UserId;
use nebula_plugin::ResolvedPlugin;
use nebula_schema::AuthoredValue;

use super::*;
use crate::CorePlugin;

/// A complete input; `change` spoils one part of it.
fn authored(change: impl FnOnce(&mut Value)) -> Value {
    let mut input = json!({
        "question": "Pay invoice 17?",
        "details": "ACME, 1 200 EUR",
        "choices": [
            {"port": "approved", "label": "Approve"},
            {"port": "declined", "label": "Decline", "needs_comment": true}
        ],
        "assignees": ["Ann@Example.com", "usr_01JH2Q8ZPV9M3T7K5R1W4X6Y8Z"],
        "open_for": {"amount": 2, "unit": "days"},
        "data": {"invoice": 17}
    });
    change(&mut input);
    input
}

/// The input as the action gets it: through the schema and into its type.
fn admit(input: Value) -> Result<AskInput, Vec<String>> {
    let paths = |report: ValidationReport| {
        report
            .errors()
            .map(|error| error.path().to_string())
            .collect::<Vec<_>>()
    };
    AskInput::schema()
        .expect("a valid catalog definition")
        .validate(AuthoredValue::from_data(input).expect("literal data"))
        .map_err(paths)?
        .resolve_data()
        .map_err(paths)?
        .into_typed()
        .map_err(|error| vec![error.code().to_owned()])
}

/// What the run says about a question that was not asked.
fn reason(error: &ActionError) -> String {
    let ActionError::Fatal { error, .. } = error else {
        panic!("asking again would not help: {error:?}");
    };
    error.to_string()
}

async fn run(input: AskInput) -> Result<ActionResult<Value>, ActionError> {
    CoreAsk
        .execute(input, &TestContextBuilder::new().build())
        .await
}

#[tokio::test]
async fn it_puts_the_question_and_waits() {
    let input = admit(authored(|_| ())).expect("a complete input");
    let ActionResult::Wait {
        condition: WaitCondition::Question(question),
        timeout,
        partial_output,
    } = run(input).await.expect("the question can be asked")
    else {
        panic!("the node must wait for a person");
    };
    assert_eq!(question.text, "Pay invoice 17?");
    assert_eq!(question.details.as_deref(), Some("ACME, 1 200 EUR"));
    let choices: Vec<_> = question
        .choices
        .iter()
        .map(|choice| (choice.port.as_str(), &*choice.label, choice.needs_comment))
        .collect();
    assert_eq!(
        choices,
        [
            ("approved", "Approve", false),
            ("declined", "Decline", true)
        ]
    );
    let people: Vec<_> = question
        .assignees
        .iter()
        .flatten()
        .map(Assignee::as_str)
        .collect();
    assert_eq!(
        people,
        ["ann@example.com", "usr_01JH2Q8ZPV9M3T7K5R1W4X6Y8Z"]
    );
    assert_eq!(timeout, Some(Duration::from_hours(48)));
    assert_eq!(
        partial_output.and_then(ActionOutput::into_value),
        Some(json!({"invoice": 17}))
    );
}

#[tokio::test]
async fn it_asks_with_a_form() {
    let field = json!({"name": "cost_centre", "label": "Cost centre", "type": "text",
                       "required": true});
    let input = admit(authored(|input| {
        input["fields"] = json!([field, {"name": "pay_on", "label": "Pay on", "type": "date"}]);
        input["proposal"] = json!({"cost_centre": "4711", "pay_on": "soon", "other": 1});
        input["choices"][1]["skip_form"] = json!(true);
    }))
    .expect("a form");
    let ActionResult::Wait {
        condition: WaitCondition::Question(question),
        ..
    } = run(input).await.expect("the question can be asked")
    else {
        panic!("the node must wait for a person");
    };
    assert_eq!(question.form.fields().len(), 2);
    assert_eq!(
        Value::from(question.proposal.clone()),
        json!({"cost_centre": "4711"})
    );
    let skips: Vec<_> = question.choices.iter().map(|c| c.skip_form).collect();
    assert_eq!(skips, [false, true]);

    for (fields, place) in [
        (json!([field, field]), "/fields"),
        (
            json!([{"name": "a b", "label": "A", "type": "text"}]),
            "/fields/0/name",
        ),
        (
            json!([{"name": "a", "label": "A", "type": "choice"}]),
            "/fields/0/options",
        ),
        (
            json!([{"name": "a", "label": "A", "type": "file"}]),
            "/fields/0/type",
        ),
    ] {
        let refused = admit(authored(|input| input["fields"] = fields.clone()));
        let places = refused.expect_err("this makes no form");
        assert!(places[0].starts_with(place), "{fields}: {places:?}");
    }
}

#[tokio::test]
async fn without_names_everybody_who_runs_workflows_may_answer() {
    let input = admit(json!({
        "question": "Go on?",
        "choices": [{"port": "go", "label": "Go"}],
        "open_for": {"amount": 1, "unit": "weeks"}
    }))
    .expect("the rest is optional");
    let ActionResult::Wait {
        condition: WaitCondition::Question(question),
        partial_output,
        ..
    } = run(input).await.expect("the question can be asked")
    else {
        panic!("the node must wait for a person");
    };
    assert_eq!(question.assignees, None);
    assert_eq!(
        partial_output.and_then(ActionOutput::into_value),
        Some(Value::Null)
    );
}

/// A lookup that finds nobody must not open the question to all.
#[tokio::test]
async fn an_empty_list_of_people_is_not_everybody() {
    for nobody in [json!([]), json!(null), json!([""])] {
        let refused = admit(authored(|input| input["assignees"] = nobody.clone()))
            .expect_err("the schema refuses it, also when an expression gives it");
        assert!(
            refused[0].starts_with("/assignees"),
            "{nobody}: {refused:?}"
        );
    }
    let mut input = admit(authored(|_| ())).expect("a complete input");
    input.assignees = Some(Vec::new());
    let error = reason(&run(input).await.expect_err("nobody could answer"));
    assert!(error.contains("names nobody"), "{error}");
}

/// A name that names nobody shows when the workflow is activated, and the form
/// takes every name that the question takes.
#[test]
fn a_name_is_a_user_id_or_an_address() {
    let id = UserId::new().to_string();
    for (name, is_a_person) in [
        (&*id, true),
        ("Ann@Example.com", true),
        ("  bob+x@example.com ", true),
        ("пётр@пример.рф", true),
        ("Ann Smith", false),
        ("ann", false),
        ("@example.com", false),
        ("ann@", false),
        ("a@b@c", false),
        ("a b@c.d", false),
        ("usr_1", false),
    ] {
        assert_eq!(name.parse::<Assignee>().is_ok(), is_a_person, "{name}");
        let admitted = admit(authored(|input| input["assignees"] = json!([id, name])));
        match admitted {
            Ok(_) => assert!(is_a_person, "{name}"),
            Err(places) => {
                assert!(!is_a_person, "{name}: {places:?}");
                assert_eq!(places, ["/assignees/1"], "{name}");
            },
        }
    }
}

#[tokio::test]
async fn a_wrong_name_is_not_repeated() {
    let mut input = admit(authored(|_| ())).expect("a complete input");
    input.assignees = Some(vec![UserId::new().to_string(), "Ann Smith".into()]);
    let error = reason(&run(input).await.expect_err("this names nobody"));
    assert!(error.contains("`assignees` 2"), "{error}");
    assert!(!error.contains("Ann"), "{error}");
}

#[tokio::test]
async fn a_question_has_an_end() {
    assert_eq!(
        admit(authored(|input| {
            input.as_object_mut().expect("an object").remove("open_for");
        }))
        .expect_err("required"),
        ["/open_for"]
    );
    for (open_for, time) in [
        (json!({"amount": 5, "unit": "minutes"}), 300),
        (json!({"amount": 525_600, "unit": "minutes"}), 31_536_000),
        (json!({"amount": 8_760, "unit": "hours"}), 31_536_000),
        (json!({"amount": 365, "unit": "days"}), 31_536_000),
        (json!({"amount": 52, "unit": "weeks"}), 31_449_600),
    ] {
        let input =
            admit(authored(|input| input["open_for"] = open_for.clone())).expect("a valid form");
        let ActionResult::Wait { timeout, .. } = run(input).await.expect("within a year") else {
            panic!("{open_for}: the node must wait");
        };
        assert_eq!(timeout, Some(Duration::from_secs(time)), "{open_for}");
    }
    for (amount, unit) in [
        (525_601, "minutes"),
        (8_761, "hours"),
        (366, "days"),
        (53, "weeks"),
        (u32::MAX, "weeks"),
    ] {
        let too_long = json!({"amount": amount, "unit": unit});
        let input = admit(authored(|input| input["open_for"] = too_long.clone()));
        assert_eq!(
            input.expect_err("over a year"),
            ["/open_for/amount"],
            "{too_long}"
        );
        // The form is not asked when the parameters are built in Rust.
        let mut input = admit(authored(|_| ())).expect("a complete input");
        input.open_for = serde_json::from_value(too_long).expect("a time");
        let error = run(input).await.expect_err("over a year");
        assert!(reason(&error).contains("365 days"));
    }
    for refused in [
        json!({"amount": 0, "unit": "days"}),
        json!({"amount": 5, "unit": "seconds"}),
        json!({"amount": 5}),
    ] {
        admit(authored(|input| input["open_for"] = refused.clone())).expect_err("not a time");
    }
}

/// The compiler reads the ports from `choices`, so what cannot be a port is
/// refused before the workflow runs.
#[test]
fn a_choice_is_a_port_of_its_own() {
    let choice = |port: &str| json!({"port": port, "label": "Label"});
    for refused in [
        "no_answer",
        "error",
        "out",
        "default",
        "два",
        "a b",
        "_a",
        "",
    ] {
        let paths = admit(authored(|input| {
            input["choices"] = json!([choice(refused)]);
        }))
        .expect_err(refused);
        assert_eq!(paths, ["/choices/0/port"], "{refused}");
    }
    for refused in [
        json!([]),
        json!([choice("yes"), choice("yes")]),
        json!(
            (0..=MAX_QUESTION_CHOICES)
                .map(|n| choice(&format!("c{n}")))
                .collect::<Vec<_>>()
        ),
    ] {
        let paths = admit(authored(|input| input["choices"] = refused.clone()))
            .expect_err("not a set of ports");
        assert!(paths[0].starts_with("/choices"), "{refused}: {paths:?}");
    }
}

#[test]
fn ports_and_the_form_cannot_come_from_an_expression() {
    let schema = AskInput::schema().expect("a valid catalog definition");
    for key in [field_key!("choices"), field_key!("fields")] {
        let property = schema.find_property(&key).expect("the field is declared");
        assert_eq!(
            *property.expression(),
            nebula_schema::ExpressionMode::Forbidden,
            "{key}"
        );
    }
}

#[test]
fn the_catalog_shows_a_gate_with_a_port_for_no_answer() {
    let plugin = ResolvedPlugin::from(CorePlugin::try_new().expect("the manifest is valid"))
        .expect("the plugin resolves");
    let ask = plugin
        .action(&nebula_core::ActionKey::new("core.ask").expect("a key"))
        .expect("registered")
        .definition();
    assert!(ask.is_gate());
    let ports: Vec<_> = ask
        .outputs()
        .iter()
        .map(|port| (port.key(), port.is_dynamic()))
        .collect();
    assert_eq!(ports, [("choice", true), ("no_answer", false)]);
}
