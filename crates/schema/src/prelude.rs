//! Common imports for schema-definition code.
//!
//! Bring this into scope with `use nebula_schema::prelude::*;` to get
//! everything needed to define and validate schemas without spelling out
//! each import individually.
//!
//! Covers:
//! - The property authoring surface (`Property`, `PropertyRef`) plus the legacy
//!   `Property` carrier during migration.
//! - The property variants an author declares (`StringField`, `SecretField`, `NumberField`,
//!   `BooleanField`, `SelectField`, `ObjectField`, `ListField`, `ModeField`, `CodeField`,
//!   `FileField` with its value `File`, `JsonField`, `DynamicField`, `UseField` with its value
//!   `ComponentRef`, `NoticeField`) and their companions (`ModeVariant`, `NoticeSeverity`,
//!   `UseTarget`).
//! - The closure-style DSL trait (`PropertyCollector`) so `.string()/.select()/…` are discoverable on
//!   `SchemaBuilder` without a separate import.
//! - The derive family: `HasSchema` / `HasSelectOptions` traits, the `EnumSelect` derive macro, and
//!   the `field_key!` macro. The `Schema` derive macro lives at `nebula_schema::Schema` — the same
//!   path as the `Schema` aggregate type (Rust allows a type and a derive macro to share a name);
//!   it isn't re-exported here because a prelude can't hold both meanings of the same identifier.
//! - `SecretInput`, the explicit owned-and-zeroizing leaf contract for derived secret properties.
//! - `Rule` + `Predicate` for `visible_when` / `required_when` / `active_when`.

pub use nebula_schema_macros::EnumSelect;
pub use nebula_validator::{Predicate, Rule, TextFormat};

pub use crate::{
    AuthoredValue, BooleanField, CodeField, CompiledProgram, CompiledValue, ComponentRef,
    DynamicField, EvalFuture, Expression, ExpressionContext, ExpressionMode, FieldKey, FieldPath,
    File, FileField, HasSchema, HasSelectOptions, InputHint, JsonField, ListField, LoaderContext,
    LoaderRegistry, ModeField, ModeVariant, NoticeField, NoticeSeverity, NumberField, ObjectField,
    Patch, PendingValidation, ProgramSyntax, Property, PropertyRef, RedactedLoaderContext,
    RequiredMode, ResolvedValue, ResolvedValues, RootShape, ScalarKind, ScalarSchema, ScalarValue,
    Schema, SchemaBuilder, SecretField, SecretInput, SecretValue, SecretWire, SelectField,
    SelectOption, Severity, StringField, Transformer, UseField, UseTarget, ValidSchema,
    ValidValues, ValidationError, ValidationReport, ValuePath, ValueTree, VisibilityMode,
    builder::PropertyCollector, field_key,
};

#[cfg(test)]
mod coverage_smoke {
    //! Fails to compile if an item listed in the prelude doc comment stops
    //! being re-exported. Add any newly-documented item here.

    use super::*;

    #[expect(dead_code)]
    fn touch_all_reexports() {
        fn _j<T: HasSchema>(_: &T) {}
        fn _k<T: HasSelectOptions>(_: &T) {}
        fn _l<T: PropertyCollector>(_: T) {}
        fn _m<T: SecretInput>(_: &T) {}

        // Property variants.
        fn _f(_: &StringField, _: &SecretField, _: &NumberField, _: &BooleanField) {}
        fn _g(_: &SelectField, _: &ObjectField, _: &ListField, _: &ModeField) {}
        fn _h(_: &CodeField, _: &FileField, _: &File, _: &DynamicField) {}
        fn _i(_: &JsonField, _: &NoticeField, _: &UseField, _: &UseTarget, _: &ComponentRef) {}
        let _: Option<Property> = None;
        let _: Option<PropertyRef> = None;
        // Property-variant companions.
        let _: Option<NoticeSeverity> = None;
        let _: Option<ModeVariant> = None;
        // Derive family (traits + `EnumSelect` macro is only touched at use sites).
        // Rule-building.
        let _: Option<Rule> = None;
        let _: Option<Predicate> = None;
        // Secret material.
        let _: Option<SecretValue> = None;
        {
            use crate::SecretString;
            let s = SecretValue::String(SecretString::new("prelude-coverage".to_owned()));
            let _w = SecretWire(&s);
        }
        // DSL trait.
    }
}
