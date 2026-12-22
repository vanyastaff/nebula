use nebula_schema::Schema;

#[derive(Schema)]
struct Bad {
    mode: String,
    #[property(display(visible_when(eq(field(mode), "custom"))))]
    body: String,
}

fn main() {}
