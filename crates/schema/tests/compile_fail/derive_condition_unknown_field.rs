use nebula_schema::Schema;

#[derive(Schema)]
struct Bad {
    #[property(display(visible_when(eq(field(preset), "custom"))))]
    body: Option<String>,
}

fn main() {}
