use nebula_schema::{HasSchema, Schema, ValidSchema, ValidationReport};

struct Address;

impl HasSchema for Address {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        ValidSchema::scalar(nebula_schema::ScalarSchema::string())
    }
}

#[derive(Schema)]
struct Shown {
    #[property(display(widget = select))]
    address: Address,
}

#[derive(Schema)]
struct Filled {
    #[property(input(default = "Main street"))]
    address: Address,
}

fn main() {}
