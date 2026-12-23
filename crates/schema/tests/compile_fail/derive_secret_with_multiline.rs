use nebula_schema::Schema;

#[derive(Schema)]
#[allow(dead_code)]
struct Bad {
    #[property(input(secret), display(widget = textarea))]
    api_key: String,
}

fn main() {
    let _ = Bad::schema();
}
