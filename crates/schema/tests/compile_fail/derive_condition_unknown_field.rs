use nebula_schema::Schema;

#[derive(Schema)]
struct Bad {
    #[property(display(visible_when(eq(field(mdoe), "custom"))))]
    body: Option<String>,
}

fn main() {}
