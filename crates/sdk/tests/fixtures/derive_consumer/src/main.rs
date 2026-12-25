use nebula::integration::credential::StaticResolveResult;
use nebula::prelude::*;

#[derive(Debug, Deserialize, Schema)]
#[serde(crate = "nebula::serde")]
struct SchemaPayload {
    #[property(
        display(label = "Name", widget = text),
        input(expressions = forbidden),
        validate(non_empty, length(min = 1, max = 64))
    )]
    name: String,
    #[property(validate(items(min = 1, max = 3), unique))]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, Schema)]
#[serde(crate = "nebula::serde")]
struct NestedPayload {
    #[property(within(tags(input(required_when(eq(field(kind), "tagged"))))))]
    child: SchemaPayload,
    kind: Option<String>,
}

struct Channels;

impl OptionSource for Channels {
    type Access = ();
    const KEY: &'static str = "contract.channels";

    async fn load(_: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        Ok(vec![SelectOption::new("C1", "general")].into())
    }
}

struct Columns;

impl FieldSource for Columns {
    type Access = ();
    const KEY: &'static str = "contract.columns";

    async fn load(_: LoaderContext) -> Result<Vec<SourceField>, ValidationError> {
        Ok(vec![SourceField::new("Order no.", Property::integer)])
    }
}

#[derive(Schema)]
#[allow(dead_code)]
struct SourcesPayload {
    workspace: String,
    #[property(options(source = Channels, depends_on(workspace)))]
    channel: String,
    #[property(fields(source = Columns, depends_on(channel)))]
    row: Map<String, Value>,
}

#[derive(Debug, Deserialize, Schema, PartialEq)]
#[serde(crate = "nebula::serde")]
struct UnitPayload;

#[derive(Debug, Deserialize, Schema, PartialEq)]
#[serde(crate = "nebula::serde")]
struct EmptyRecord {}

#[derive(Action)]
#[action(key = "contract.scalar", name = "Scalar contract", input = u8, output = ())]
struct ScalarAction;

#[derive(Validator)]
struct ValidatedPayload {
    #[validate(min_length = 1)]
    name: String,
}

#[derive(Action)]
#[action(
    key = "contract.action",
    name = "Contract action",
    version = "2.5.0-rc.7+build.009",
    input = Value,
    output = Value,
    upgrades = upgrades_of_contract_action
)]
struct ContractAction;

fn upgrades_of_contract_action() -> [ActionUpgrade; 1] {
    [ActionUpgrade::from_version(&MetadataVersion::new(1, 0, 0))
        .move_value("/people/*/email", "/people/*/address")
        .replace_value("/format", [("markdown", "md")])
        .set_missing("/priority", "normal")
        .remove("/preview")]
}

#[derive(Debug, Plugin)]
#[plugin(key = "contract", name = "Contract plugin")]
struct ContractPlugin;

#[derive(Resource)]
struct ContractResource;

#[derive(Clone, Schema, ResourceConfig)]
#[config(schema = external)]
struct ContractConfig {
    #[property(display(widget = checkbox))]
    enabled: bool,
}

#[derive(Clone, ResourceConfig)]
struct UnitConfig;

#[derive(AuthScheme)]
#[auth_scheme(pattern = NoAuth, family = NoAuthFamily, public)]
struct ContractAuthScheme {}

struct ContractCredential;

#[derive(Debug, Deserialize, Schema)]
#[serde(crate = "nebula::serde")]
struct CredentialProperties {
    #[property(
        display(label = "Token", widget = password),
        input(secret, expressions = forbidden),
        validate(non_empty)
    )]
    token: SecretString,
}

#[credential(key = "contract.credential", name = "Contract credential")]
impl ContractCredential {
    type Config = CredentialProperties;
    type Scheme = SecretToken;
    type State = SecretToken;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        properties: &CredentialProperties,
        _context: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            properties.token.clone(),
        )))
    }
}

fn main() {
    let nested: NestedPayload =
        nebula::serde_json::from_value(nebula::json!({ "child": { "name": "nested value" } }))
            .expect("SDK-renamed serde derives decode nested payloads");
    assert_eq!(nested.child.name, "nested value");
    assert_eq!(nested.kind, None);
    let schema = schema_of::<NestedPayload>().unwrap();
    assert!(schema.find_property(&field_key!("child")).is_some());
    let tagged_without_tags = nebula::params! {
        data;
        "child" => nebula::json!({ "name": "a" }),
        "kind" => "tagged"
    }
    .unwrap();
    assert!(
        schema.validate(tagged_without_tags).is_err(),
        "the outer record requires a field of the nested one"
    );
    let scalar = schema_of::<u8>().unwrap();
    let RootShape::Scalar(domain) = scalar.root_shape() else {
        panic!("a primitive must publish a scalar root");
    };
    assert_eq!(domain.kind(), ScalarKind::Integer);
    let unit = schema_of::<UnitPayload>().unwrap();
    assert_eq!(unit.scalar_schema().unwrap().kind(), ScalarKind::Null);
    let record = schema_of::<EmptyRecord>().unwrap();
    assert!(matches!(record.root_shape(), RootShape::Record(_)));
    assert!(
        record
            .validate(nebula::params! { data; () }.unwrap())
            .is_err()
    );
    let _: ActionMetadata = ScalarAction::metadata();

    let payload = ValidatedPayload {
        name: "valid".to_owned(),
    };
    payload.validate_fields().expect("payload is valid");
    let mut loaders = LoaderRegistry::new();
    SourcesPayload::register_loaders(&mut loaders);
    schema_of::<SourcesPayload>()
        .unwrap()
        .check_loaders(&loaders)
        .expect("the derive registers the sources it names");
    let schema = schema_of::<SchemaPayload>().expect("valid test catalog definition");
    let authored = nebula::params! { data; "name" => "{{ literal }}" }.unwrap();
    assert_eq!(
        authored.get("name").and_then(AuthoredValue::as_str),
        Some("{{ literal }}")
    );
    assert!(schema.find_property(&field_key!("name")).is_some());
    assert!(
        schema
            .validate(nebula::params! { data; "name" => "" }.unwrap())
            .is_err()
    );
    let tagged = schema
        .validate(nebula::params! { data; "name" => "Example", "tags" => ["a", "b"] }.unwrap())
        .unwrap()
        .resolve_data()
        .unwrap()
        .into_typed::<SchemaPayload>()
        .unwrap();
    assert_eq!(tagged.tags, Some(vec!["a".to_owned(), "b".to_owned()]));
    let duplicates = schema
        .validate(nebula::params! { data; "name" => "Example", "tags" => ["a", "a"] }.unwrap())
        .unwrap_err();
    assert!(duplicates.errors().any(|error| error.code() == "items.unique"));
    let properties_schema = schema_of::<CredentialProperties>().unwrap();
    let secret_input = properties_schema
        .validate(nebula::params! { data; "token" => "sdk-property-secret" }.unwrap())
        .unwrap()
        .resolve_data()
        .unwrap();
    assert!(!format!("{secret_input:?}").contains("sdk-property-secret"));
    let properties: CredentialProperties = secret_input
        .into_typed_exposing_secrets()
        .unwrap();
    assert_eq!(properties.token.expose_secret(), "sdk-property-secret");
    assert!(!format!("{properties:?}").contains("sdk-property-secret"));
    let _: Metadata = ContractCredential::metadata();
    let _: ActionMetadata = <ContractAction as Action>::metadata();
    let _ = ContractPlugin.manifest();
    let _ = ContractConfig { enabled: true }.fingerprint();
    let config = schema_of::<ContractConfig>().expect("named config declares its fields");
    assert!(matches!(
        config.find_property(&field_key!("enabled")),
        Some(Property::Boolean(_))
    ));
    assert!(
        config
            .validate(nebula::params! { data; "enabled" => "true" }.unwrap())
            .is_err()
    );
    let unit_config = schema_of::<UnitConfig>().expect("unit resource config has a valid schema");
    assert_eq!(
        unit_config.scalar_schema().unwrap().kind(),
        ScalarKind::Null
    );
    let _ = <ContractAuthScheme as AuthSchemeContract>::pattern();
    let _ = ContractResource;
}
