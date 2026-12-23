use nebula_schema::Schema;

#[derive(Schema)]
struct Address {
    city: String,
}

#[derive(Schema)]
struct Order {
    #[property(validate(file(max_size = 1024)))]
    address: Address,
}

fn main() {
    let _ = <Order as nebula_schema::HasSchema>::schema();
}
