use nebula_schema::Schema;

#[derive(Schema)]
struct Input {
    #[property(validate(format = decimal))]
    total: f64,
}

fn main() {}
