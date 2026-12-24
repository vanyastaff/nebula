//! Declarations that `#[derive(Schema)]` refuses, with what it says about them.

use proc_macro2::TokenStream;
use quote::quote;

fn refusal(input: TokenStream) -> String {
    let shown = input.to_string();
    let input = syn::parse2(input).expect("a declaration");
    match super::expand(input) {
        Ok(_) => panic!("accepted: {shown}"),
        Err(error) => error.to_string(),
    }
}

fn accept(input: TokenStream) -> TokenStream {
    let expansion = super::expand(syn::parse2(input).expect("a declaration")).expect("a schema");
    syn::parse2::<syn::File>(expansion.clone()).expect("valid Rust");
    expansion
}

#[test]
fn a_serde_option_that_changes_the_wire_is_refused() {
    for option in [
        quote!(with = "adapter"),
        quote!(serialize_with = "write"),
        quote!(deserialize_with = "read"),
        quote!(getter = "value"),
    ] {
        for input in [
            quote!(
                struct Record {
                    #[serde(#option)]
                    value: String,
                }
            ),
            quote!(
                enum Union {
                    Item {
                        #[serde(#option)]
                        value: String,
                    },
                }
            ),
            quote!(
                enum Union {
                    Item(#[serde(#option)] Record),
                }
            ),
        ] {
            let message = refusal(input);
            assert!(
                message.contains("cannot state what this serde option"),
                "{message}"
            );
        }
    }
    for container in [
        quote!(from = "Wire"),
        quote!(try_from = "Wire"),
        quote!(into = "Wire"),
    ] {
        for input in [
            quote!(
                #[serde(#container)]
                struct Record {
                    value: String,
                }
            ),
            quote!(
                #[serde(#container)]
                struct Name(String);
            ),
            quote!(
                #[serde(#container)]
                enum Union {
                    Item(Record),
                }
            ),
        ] {
            let message = refusal(input);
            assert!(
                message.contains("cannot state what this serde option"),
                "{message}"
            );
        }
    }
    let message = refusal(quote!(
        struct Record {
            #[serde(skip_serializing_if = "String::is_empty")]
            value: String,
        }
    ));
    assert!(
        message.contains("only Option::is_none or Patch::is_keep"),
        "{message}"
    );
}

#[test]
fn a_serde_option_that_keeps_the_wire_is_taken() {
    accept(quote!(
        #[serde(deny_unknown_fields, crate = "serde", bound = "")]
        struct Record<'a> {
            #[serde(borrow)]
            value: Name<'a>,
            #[serde(skip_serializing_if = "Option::is_none")]
            note: Option<String>,
            #[serde(skip_serializing_if = "::std::option::Option::is_none")]
            other: Option<String>,
            #[serde(skip_serializing_if = "Patch::is_keep")]
            title: Patch<String>,
            #[serde(skip_serializing_if = "nebula_schema::Patch::is_keep")]
            body: Patch<String>,
        }
    ));
}

#[test]
fn a_serde_default_needs_its_literal() {
    for input in [
        quote!(
            struct Record {
                #[serde(default)]
                value: String,
            }
        ),
        quote!(
            struct Record {
                #[serde(default = "five")]
                value: u32,
            }
        ),
        quote!(
            struct Record {
                #[serde(default)]
                #[property(input(default = 5))]
                value: u32,
            }
        ),
        quote!(
            enum Union {
                Item {
                    #[serde(default)]
                    value: String,
                },
            }
        ),
    ] {
        let message = refusal(input);
        assert!(
            message.contains("needs the same value in the schema"),
            "{message}"
        );
    }
    let message = refusal(quote!(
        #[serde(default)]
        struct Record {
            value: String,
        }
    ));
    assert!(message.contains("default of the whole struct"), "{message}");

    let expansion = accept(quote!(
        struct Record {
            #[property(input(default = 5))]
            #[serde(default = "five")]
            value: u32,
        }
    ))
    .to_string();
    assert!(expansion.contains("five ()"), "{expansion}");
    assert!(expansion.contains("derive.default_mismatch"), "{expansion}");
}

#[test]
fn a_type_that_contains_itself_is_refused() {
    for input in [
        quote!(
            struct Node {
                next: Option<Box<Node>>,
            }
        ),
        quote!(
            struct Node {
                children: Vec<Self>,
            }
        ),
        quote!(
            struct Node(Box<Node>);
        ),
        quote!(
            enum Tree {
                Leaf,
                Branch { children: Vec<Tree> },
            }
        ),
        quote!(
            enum Tree {
                Leaf,
                Branch(Box<Tree>),
            }
        ),
    ] {
        let message = refusal(input);
        assert!(message.contains("cannot contain itself"), "{message}");
    }
    accept(quote!(
        struct Node {
            other: outside::Node,
            #[serde(skip)]
            parent: Option<Box<Node>>,
        }
    ));
}

#[test]
fn a_newtype_has_only_the_schema_of_its_payload() {
    for (input, reason) in [
        (
            quote!(
                struct Name(Option<String>);
            ),
            "newtype over Option, Patch or Vec",
        ),
        (
            quote!(
                struct Names(Vec<String>);
            ),
            "newtype over Option, Patch or Vec",
        ),
        (
            quote!(
                struct Pair(String, String);
            ),
            "named fields, newtypes and unit",
        ),
        (
            quote!(
                struct Name(#[serde(default)] String);
            ),
            "serde options do not apply",
        ),
        (
            quote!(
                #[schema(reserved("old"))]
                struct Name(String);
            ),
            "no keys of its own",
        ),
        (
            quote!(
                #[serde(transparent)]
                struct Pair {
                    first: String,
                    second: String,
                }
            ),
            "exactly one field",
        ),
        (
            quote!(
                #[serde(tag = "kind")]
                struct Record {
                    value: String,
                }
            ),
            "belongs to an enum",
        ),
    ] {
        let message = refusal(input);
        assert!(message.contains(reason), "{message}");
    }
}

#[test]
fn a_named_condition_is_checked_before_its_first_use() {
    for (conditions, reason) in [
        (
            quote!(condition(a, is_true(field(absent)))),
            "no inbound field",
        ),
        (
            quote!(condition(a, is_true(field(hidden)))),
            "no inbound field",
        ),
        (
            quote!(condition(a, condition(missing))),
            "undefined named condition",
        ),
        (
            quote!(condition(a, condition(b)), condition(b, condition(a))),
            "recursive named condition",
        ),
        (
            quote!(condition(a, custom_rust(field(ok)))),
            "unknown condition",
        ),
        (
            quote!(condition(a, is_true(root("/ok")))),
            "instead of root",
        ),
        (
            quote!(
                condition(a, is_true(field(ok))),
                condition(a, is_false(field(ok)))
            ),
            "duplicate",
        ),
    ] {
        let message = refusal(quote!(
            #[schema(#conditions)]
            struct Input {
                ok: bool,
                #[serde(skip_deserializing)]
                hidden: bool,
            }
        ));
        assert!(message.contains(reason), "{message}");
    }
    for input in [
        quote!(
            #[schema(condition(a, is_true(field(ok))))]
            struct Name(String);
        ),
        quote!(
            #[schema(condition(a, is_true(field(ok))))]
            struct Unit;
        ),
    ] {
        let message = refusal(input);
        assert!(
            message.contains("needs a struct with named fields"),
            "{message}"
        );
    }
}

#[test]
fn within_adds_only_conditions_to_named_fields() {
    let options = quote!(Option<Options>);
    for (within, ty, reason) in [
        (quote!(), &options, "at least one field"),
        (
            quote!(limit(), limit(display(hidden))),
            &options,
            "takes `display(visible_when(..))`",
        ),
        (
            quote!(limit(display(
                label = "Limit",
                visible_when(is_true(field(on)))
            ))),
            &options,
            "where the field is declared",
        ),
        (
            quote!(limit(input(secret, required_when(is_true(field(on)))))),
            &options,
            "where the field is declared",
        ),
        (
            quote!(limit(
                validate(non_empty),
                input(required_when(is_true(field(on))))
            )),
            &options,
            "where the field is declared",
        ),
        (
            quote!(limit(within(deep(display(visible_when(is_true(field(
                on
            )))))))),
            &options,
            "where the field is declared",
        ),
        (
            quote!(
                limit(display(visible_when(is_true(field(on))))),
                limit(input(required_when(is_true(field(on)))))
            ),
            &options,
            "duplicate property setting `limit`",
        ),
        (
            quote!(limit(display(visible_when(is_true(field(limit)))))),
            &options,
            "no inbound field with this name",
        ),
        (
            quote!(limit(display(visible_when(is_true(field(on)))))),
            &quote!(Option<String>),
            "applies to a struct that derives `Schema`",
        ),
        (
            quote!(limit(display(visible_when(is_true(field(on)))))),
            &quote!(Vec<u32>),
            "applies to a struct that derives `Schema`",
        ),
    ] {
        let message = refusal(quote!(
            struct Request {
                on: bool,
                #[property(within(#within))]
                options: #ty,
            }
        ));
        assert!(message.contains(reason), "{message}");
    }
    let message = refusal(quote!(
        enum Union {
            #[property(within(limit(display(visible_when(is_true(field(on)))))))]
            Item(Record),
        }
    ));
    assert!(message.contains("this enum variant"), "{message}");
}
