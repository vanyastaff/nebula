use nebula_schema::Schema;

#[derive(Schema)]
struct Invalid {
    #[property(input(expressions = forbidden, expressions = allowed))]
    text: String,
}

fn main() {}
