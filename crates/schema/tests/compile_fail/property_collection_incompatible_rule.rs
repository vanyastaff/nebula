use nebula_schema::Schema;

#[derive(Schema)]
struct Invalid {
    #[property(validate(items(min = 1), length(min = 1)))]
    values: Vec<u8>,
}

fn main() {}
