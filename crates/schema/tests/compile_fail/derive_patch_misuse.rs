//! A `Patch` belongs around a whole value that has an old one to keep.

use nebula_schema::{Patch, Schema};
use serde::Deserialize;

#[derive(Schema)]
struct Wrapped {
    title: Option<Patch<String>>,
}

#[derive(Schema)]
struct Emptied {
    title: Patch<Option<String>>,
}

#[derive(Schema)]
struct Items {
    tags: Vec<Patch<String>>,
}

#[derive(Schema)]
struct Whole(Patch<String>);

#[derive(Schema, Deserialize)]
struct Defaulted {
    #[serde(default)]
    title: Patch<String>,
}

#[derive(Schema)]
struct Prefilled {
    #[property(input(default = null))]
    title: Patch<String>,
}

mod other {
    pub struct Patch<T>(pub T);
}

#[derive(Schema)]
struct Namesake {
    title: other::Patch<String>,
}

fn main() {}
