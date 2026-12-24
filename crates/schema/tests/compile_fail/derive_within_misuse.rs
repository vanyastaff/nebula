//! `within(..)` names fields of a nested struct that can be left out.

use nebula_schema::{EnumSelect, Schema};

#[derive(Schema)]
struct Common {
    note: Option<String>,
}

#[derive(Schema)]
struct Options {
    always: String,
    #[property(input(required))]
    asked: Option<String>,
    #[property(display(hidden))]
    internal: Option<String>,
    on: bool,
    #[property(input(required_when(is_true(field(on)))))]
    sometimes: Option<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(EnumSelect)]
enum Level {
    Low,
}

#[derive(Schema)]
struct Misspelled {
    mode: String,
    #[property(within(limits(display(visible_when(eq(field(mode), "a"))))))]
    options: Options,
}

#[derive(Schema)]
struct AlwaysThere {
    mode: String,
    #[property(within(always(display(visible_when(eq(field(mode), "a"))))))]
    options: Options,
}

#[derive(Schema)]
struct Required {
    mode: String,
    #[property(within(asked(display(visible_when(eq(field(mode), "a"))))))]
    options: Vec<Options>,
}

#[derive(Schema)]
struct Hidden {
    mode: String,
    #[property(within(internal(display(visible_when(eq(field(mode), "a"))))))]
    options: Option<Options>,
}

#[derive(Schema)]
struct HiddenAndRequired {
    mode: String,
    #[property(within(sometimes(display(visible_when(eq(field(mode), "a"))))))]
    options: Options,
}

#[derive(Schema)]
struct OfAnotherStruct {
    mode: String,
    #[property(within(note(display(visible_when(eq(field(mode), "a"))))))]
    options: Options,
}

#[derive(Schema)]
struct NoStruct {
    mode: String,
    #[property(within(low(display(visible_when(eq(field(mode), "a"))))))]
    level: Option<Level>,
}

fn main() {}
