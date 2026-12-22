use nebula_schema::Schema;

#[derive(Schema)]
struct Bad {
    mode: String,
    #[property(display(hidden, visible_when(eq(field(mode), "custom"))))]
    body: Option<String>,
}

fn main() {}
