use nebula_schema::Schema;

#[derive(Schema)]
#[schema(at_least_one(email))]
struct OneField {
    email: Option<String>,
}

#[derive(Schema)]
#[schema(exactly_one(email, phone, email))]
struct SameFieldTwice {
    email: Option<String>,
    phone: Option<String>,
}

#[derive(Schema)]
#[schema(at_most_one(email, fax))]
struct UnknownField {
    email: Option<String>,
}

#[derive(Schema)]
#[schema(rule(set(field(email))))]
struct NoMessage {
    email: Option<String>,
}

#[derive(Schema)]
#[schema(rule(set(field(email)), message = " "))]
struct EmptyMessage {
    email: Option<String>,
}

#[derive(Schema)]
#[schema(at_least_one(message = "Give one", email, phone))]
struct MessageFirst {
    email: Option<String>,
    phone: Option<String>,
}

#[derive(Schema)]
#[schema(rule(eq(root("/kind"), "a"), message = "Only a"))]
struct OutsideTheRecord {
    email: Option<String>,
}

fn main() {}
