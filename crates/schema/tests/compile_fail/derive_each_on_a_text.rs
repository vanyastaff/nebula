use nebula_schema::Schema;

#[derive(Schema)]
struct Issue {
    #[property(validate(each(length(max = 50))))]
    title: String,
}

fn main() {
    let _ = <Issue as nebula_schema::HasSchema>::schema();
}
