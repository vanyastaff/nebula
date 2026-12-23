use nebula_schema::Schema;

#[derive(Schema)]
struct Input {
    #[property(validate(format = datetime))]
    at: String,
}

fn main() {}
