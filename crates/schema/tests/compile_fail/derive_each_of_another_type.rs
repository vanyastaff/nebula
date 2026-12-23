use nebula_schema::Schema;

#[derive(Schema)]
struct Issue {
    #[property(validate(each(max_bytes = 50)))]
    scores: Vec<u8>,
}

fn main() {
    let _ = <Issue as nebula_schema::HasSchema>::schema();
}
