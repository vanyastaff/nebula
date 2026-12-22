use nebula_schema::Schema;

#[derive(Schema)]
struct Bad {
    mode: String,
    #[property(input(required_when(eq(root("/mode"), "custom"))))]
    body: Option<String>,
}

fn main() {}
