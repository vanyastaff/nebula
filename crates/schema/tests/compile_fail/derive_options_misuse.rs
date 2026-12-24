use nebula_schema::{LoaderContext, LoaderResult, OptionSource, Schema, SelectOption, ValidationError};

struct Channels;

impl OptionSource for Channels {
    type Access = ();
    const KEY: &'static str = "channels";

    async fn load(_: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        Ok(Vec::new().into())
    }
}

#[derive(Schema)]
struct WithoutSource {
    #[property(options(depends_on(workspace)))]
    channel: String,
}

#[derive(Schema)]
struct UnknownDependency {
    #[property(options(source = Channels, depends_on(team)))]
    channel: String,
}

#[derive(Schema)]
struct SelfDependency {
    #[property(options(source = Channels, depends_on(channel)))]
    channel: String,
}

#[derive(Schema)]
struct PublicListOfASecret {
    #[property(input(secret), options(source = Channels))]
    token: String,
}

#[derive(Schema)]
struct RuleForTypedText {
    #[property(validate(length(max = 4)), options(source = Channels))]
    channel: String,
}

#[derive(Schema)]
struct NotAPlainValue {
    #[property(options(source = Channels))]
    enabled: bool,
}

#[derive(Schema)]
struct UnknownKey {
    #[property(options(source = Channels, mode = closed))]
    channel: String,
}

fn main() {}
