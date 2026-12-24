use nebula_schema::{FieldSource, LoaderContext, Schema, SourceField, ValidationError};
use serde_json::{Map, Value};

struct Columns;

impl FieldSource for Columns {
    type Access = ();
    const KEY: &'static str = "columns";

    async fn load(_: LoaderContext) -> Result<Vec<SourceField>, ValidationError> {
        Ok(Vec::new())
    }
}

#[derive(Schema)]
struct WithoutSource {
    #[property(fields(depends_on(table)))]
    row: Map<String, Value>,
}

#[derive(Schema)]
struct NotARecord {
    #[property(fields(source = Columns))]
    row: String,
}

#[derive(Schema)]
struct PlainSecret {
    #[property(input(secret), fields(source = Columns))]
    row: Map<String, Value>,
}

#[derive(Schema)]
struct TwoKinds {
    #[property(options(source = Columns), fields(source = Columns))]
    row: Map<String, Value>,
}

#[derive(Schema)]
struct OwnWidget {
    #[property(display(widget = list), fields(source = Columns))]
    row: Map<String, Value>,
}

fn main() {}
