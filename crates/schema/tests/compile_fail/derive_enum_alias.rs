use nebula_schema::EnumSelect;

// The schema would refuse the value that serde takes for the variant.
#[derive(EnumSelect, serde::Deserialize)]
enum Method {
    #[serde(alias = "fetch")]
    Get,
}

fn main() {}
