use nebula_schema::Schema;

#[derive(Schema)]
struct Address {
    email: Option<String>,
}

#[derive(Schema)]
enum OnNewtype {
    #[schema(at_least_one(email, phone))]
    Payload(Address),
}

#[derive(Schema)]
enum OnUnit {
    #[schema(at_least_one(email, phone))]
    Nothing,
}

#[derive(Schema)]
enum ReservedKey {
    #[schema(reserved("old"))]
    Fields { email: Option<String> },
}

#[derive(Schema)]
#[schema(at_least_one(email, phone))]
enum OnTheEnum {
    Fields {
        email: Option<String>,
        phone: Option<String>,
    },
}

fn main() {}
