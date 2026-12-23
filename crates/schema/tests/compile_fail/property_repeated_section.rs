use nebula_schema::Schema;

#[derive(Schema)]
struct Invalid {
    #[property(input(required))]
    #[property(input(required))]
    text: String,
}

fn main() {}
