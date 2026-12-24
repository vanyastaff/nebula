//! `#[serde(flatten)]` lends the fields of a derived record to the one around it,
//! and every key has one owner.

use nebula_schema::{HasSchema, Schema, ValidSchema, ValidationReport};

#[derive(Schema)]
struct Paging {
    page: u8,
    #[serde(alias = "until")]
    last: u8,
}

#[derive(Schema)]
struct Nested {
    #[serde(flatten)]
    paging: Paging,
}

#[derive(Schema)]
struct SameKey {
    page: u8,
    #[serde(flatten)]
    paging: Paging,
}

#[derive(Schema)]
struct SameAlias {
    until: u8,
    #[serde(flatten)]
    paging: Paging,
}

#[derive(Schema)]
struct SameKeyDeeper {
    #[serde(alias = "last")]
    size: u8,
    #[serde(flatten)]
    nested: Nested,
}

#[derive(Schema)]
struct Twice {
    #[serde(flatten)]
    paging: Paging,
    #[serde(flatten)]
    nested: Nested,
}

#[derive(Schema)]
#[schema(reserved("page"))]
struct Reserved {
    #[serde(flatten)]
    paging: Paging,
}

#[derive(Schema)]
#[schema(reserved("offset"))]
struct Renamed {
    page: u8,
}

#[derive(Schema)]
struct ReservedInside {
    offset: u8,
    #[serde(flatten)]
    paging: Renamed,
}

#[derive(Schema)]
struct ByHand {
    #[serde(flatten)]
    wrapper: Wrapper,
}

struct Wrapper;

impl HasSchema for Wrapper {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        <Paging as HasSchema>::schema()
    }
}

#[derive(Schema)]
#[serde(tag = "kind", content = "value")]
enum Choice {
    Paging(Paging),
}

#[derive(Schema)]
struct AnEnum {
    #[serde(flatten)]
    choice: Choice,
}

#[derive(Schema)]
struct AnOption {
    #[serde(flatten)]
    paging: Option<Paging>,
}

#[derive(Schema)]
struct AnyKey {
    #[serde(flatten)]
    rest: serde_json::Value,
}

#[derive(Schema)]
struct Described {
    #[serde(flatten)]
    #[property(display(label = "Pages"))]
    paging: Paging,
}

#[derive(Schema)]
struct Defaulted {
    #[serde(flatten, default)]
    paging: Paging,
}

#[derive(Schema)]
#[schema(at_least_one(size, paging))]
struct Asked {
    size: Option<u8>,
    #[serde(flatten)]
    paging: Paging,
}

#[derive(Schema)]
#[serde(tag = "kind", content = "value")]
enum Variant {
    Pages {
        #[serde(flatten)]
        paging: Paging,
    },
}

fn main() {}
