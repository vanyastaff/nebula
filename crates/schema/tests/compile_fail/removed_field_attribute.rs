use nebula_schema::Schema;

// `#[property(..)]` is the only attribute of a field. The one that came before it
// must fail loudly: a secret that nobody reads as one would be shown and stored.
#[derive(Schema)]
struct Old {
    #[field(secret)]
    token: String,
}

fn main() {}
