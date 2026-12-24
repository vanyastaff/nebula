use nebula_schema::EnumSelect;

// `HttpGet` and `HTTPGet` are both `httpget` in lower case — the derive must reject
// the collision with a spanned compile error rather than silently emitting two
// options with the same value.
#[derive(EnumSelect)]
#[serde(rename_all = "lowercase")]
enum Collide {
    HttpGet,
    HTTPGet,
}

fn main() {}
