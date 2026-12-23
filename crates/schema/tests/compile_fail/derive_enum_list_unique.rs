use nebula_schema::{EnumSelect, Schema};

#[derive(EnumSelect)]
#[allow(dead_code)]
enum Method {
    Get,
}

#[derive(Schema)]
struct Bad {
    // A list of an enum is one select; what a list of rows has does not apply.
    #[property(validate(unique))]
    items: Vec<Method>,
}

fn main() {}
