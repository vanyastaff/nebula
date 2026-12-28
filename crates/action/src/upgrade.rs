//! What an action's author says about the parameters of its older versions.

use nebula_metadata::MetadataVersion;
use nebula_schema::{AuthoredValue, Declared, ValidSchema, ValuePath};
use nebula_workflow::{ParameterStep, ParameterUpgrade, Replacement, StepFault, VersionLine};
use serde_json::Value;

use crate::{
    metadata::ActionKind,
    validation::{ActionPackageValidationError, ActionPackageValidationErrors},
};

/// How the parameters of an older version of an action become those of the
/// version that says so.
///
/// A new major version (before 1.0 a new minor one) may rename, move or drop
/// fields. The nodes that people have filled in keep the older form, and the
/// action says here what became of it. The steps run in the order in which they
/// are written. A place is a path of field keys, and `*` is every row of a list.
///
/// ```
/// use nebula_action::{ActionMetadata, ActionUpgrade, MetadataVersion, metadata_name};
///
/// let _metadata = ActionMetadata::new(metadata_name!("Send message"), "Sends a message")
///     .with_version(MetadataVersion::new(2, 0, 0))
///     .with_upgrade(
///         ActionUpgrade::from_version(&MetadataVersion::new(1, 0, 0))
///             .move_value("/subject", "/message/title")
///             .move_value("/recipients/*/email", "/recipients/*/address")
///             .replace_value("/format", [("markdown", "md")])
///             .set_missing("/priority", "normal")
///             .remove("/preview"),
///     );
/// ```
///
/// What the older form had is not in this build, so a wrong path there shows
/// only when a node is moved. Every place that a step leads to is checked
/// against [`Action::Input`](crate::Action::Input) when a factory admits the
/// action.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "an upgrade does nothing until the action's metadata has it"]
pub struct ActionUpgrade {
    from: VersionLine,
    steps: Vec<ParameterStep>,
    /// Texts that are no paths. The author's code has no error to handle, so
    /// admission tells them.
    malformed: Vec<String>,
}

impl ActionUpgrade {
    /// The upgrade from the versions that keep the promises of `version`: from
    /// `1.x` for any of them, before 1.0 from `0.4.x`.
    ///
    /// Without a step it says that the current form reads the older parameters as
    /// they are.
    pub const fn from_version(version: &MetadataVersion) -> Self {
        Self {
            from: VersionLine::of(version),
            steps: Vec::new(),
            malformed: Vec::new(),
        }
    }

    /// The value at `from` now stands at `to`, in the same rows.
    ///
    /// The group around `from` stays, also when it is empty then.
    /// [`remove`](Self::remove) it if the current form does not have it.
    pub fn move_value(mut self, from: &str, to: &str) -> Self {
        if let (Some(from), Some(to)) = (self.place(from), self.place(to)) {
            self.steps.push(ParameterStep::Move { from, to });
        }
        self
    }

    /// The value at `path` has another spelling: the second of each pair instead
    /// of the first.
    pub fn replace_value<F: Into<Value>, T: Into<Value>>(
        mut self,
        path: &str,
        values: impl IntoIterator<Item = (F, T)>,
    ) -> Self {
        if let Some(path) = self.place(path) {
            let values = values
                .into_iter()
                .map(|(from, to)| Replacement {
                    from: from.into(),
                    to: to.into(),
                })
                .collect();
            self.steps
                .push(ParameterStep::ReplaceValue { path, values });
        }
        self
    }

    /// Write `value` where `path` has none, if the group around it is there.
    ///
    /// For a new field that must have a value, or to keep the default of the
    /// older version when the current one has another. A node that has no
    /// parameters at all stays that way: it takes what the previous node sends.
    pub fn set_missing(mut self, path: &str, value: impl Into<Value>) -> Self {
        if let Some(path) = self.place(path) {
            let value = value.into();
            self.steps.push(ParameterStep::SetMissing { path, value });
        }
        self
    }

    /// The current form has no field at `path`.
    pub fn remove(mut self, path: &str) -> Self {
        if let Some(path) = self.place(path) {
            self.steps.push(ParameterStep::Remove { path });
        }
        self
    }

    fn place(&mut self, pointer: &str) -> Option<ValuePath> {
        let place = ValuePath::from_pointer(pointer).ok();
        if place.is_none() {
            self.malformed.push(pointer.to_owned());
        }
        place
    }
}

/// Why an [`ActionUpgrade`] cannot be admitted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum UpgradeFault {
    /// The versions are not older than the version of the action.
    #[error("these versions are not older than {0}")]
    NotOlder(MetadataVersion),
    /// Another upgrade is from the same versions.
    #[error("two upgrades are from these versions")]
    Repeated,
    /// A trigger has a configuration and no parameters.
    #[error("a trigger has no parameters to upgrade")]
    Trigger,
    /// A text is not a path.
    #[error("`{0}` is not a path like `/recipients/*/email`")]
    NotAPath(String),
    /// A step does not work on any parameters.
    #[error(transparent)]
    Step(#[from] StepFault),
    /// A step leads to a place that the input of the action does not have.
    #[error("the input has no field at `{0}`")]
    NoField(ValuePath),
    /// A step would write a secret down.
    #[error("`{0}` is a secret, and a step writes plain data")]
    Secret(ValuePath),
    /// A step would choose a component. It can only move the choice that is there.
    #[error("`{0}` takes a chosen component, and a step writes plain data")]
    Component(ValuePath),
    /// A step takes something out of a group that the input of the action does
    /// not have, and leaves the group.
    #[error("the group `{0}` is left behind and the input does not have it; remove it")]
    LeftBehind(ValuePath),
}

/// Check the upgrades against the version and the input of their action.
pub(crate) fn admit_upgrades(
    drafts: Vec<ActionUpgrade>,
    version: &MetadataVersion,
    kind: ActionKind,
    input: &ValidSchema,
) -> Result<Box<[ParameterUpgrade]>, ActionPackageValidationErrors> {
    let mut errors = Vec::new();
    let mut admitted: Vec<ParameterUpgrade> = Vec::with_capacity(drafts.len());
    for ActionUpgrade {
        from,
        steps,
        malformed,
    } in drafts
    {
        let mut faults = Vec::new();
        if from >= VersionLine::of(version) {
            faults.push(UpgradeFault::NotOlder(version.clone()));
        }
        if admitted.iter().any(|other| other.from == from) {
            faults.push(UpgradeFault::Repeated);
        }
        if kind == ActionKind::Trigger {
            faults.push(UpgradeFault::Trigger);
        }
        faults.extend(malformed.into_iter().map(UpgradeFault::NotAPath));
        let wrong = steps.iter().filter_map(|step| step.check().err());
        faults.extend(wrong.map(UpgradeFault::Step));
        // Where a wrong step leads says nothing about the others.
        if faults.is_empty() {
            faults = places_without_a_field(&steps, input);
        }
        errors.extend(
            faults
                .into_iter()
                .map(|fault| ActionPackageValidationError::InvalidUpgrade { from, fault }),
        );
        admitted.push(ParameterUpgrade { from, steps });
    }
    ActionPackageValidationErrors::check(errors)?;
    Ok(admitted.into_boxed_slice())
}

fn places_without_a_field(steps: &[ParameterStep], input: &ValidSchema) -> Vec<UpgradeFault> {
    let mut faults = Vec::new();
    let mut tell = |fault| {
        if !faults.contains(&fault) {
            faults.push(fault);
        }
    };
    for (at, step) in steps.iter().enumerate() {
        let later = &steps[at + 1..];
        match step {
            ParameterStep::Move { from, to } => {
                if let Some(group) = group_left_behind(from, &steps[at..], input) {
                    tell(UpgradeFault::LeftBehind(group));
                }
                if let Some(end) = place_after(to.clone(), later)
                    && input.declares(&end) == Declared::No
                {
                    tell(UpgradeFault::NoField(end));
                }
            },
            ParameterStep::Remove { path } => {
                if let Some(group) = group_left_behind(path, later, input) {
                    tell(UpgradeFault::LeftBehind(group));
                }
            },
            ParameterStep::SetMissing { path, value } => {
                let end = place_after(path.clone(), later);
                if let Some(fault) = end.and_then(|end| unwritable(&end, value, input)) {
                    tell(fault);
                }
            },
            ParameterStep::ReplaceValue { path, values } => {
                if let Some(end) = place_after(path.clone(), later) {
                    let written = values.iter().map(|pair| &pair.to);
                    for fault in written.filter_map(|value| unwritable(&end, value, input)) {
                        tell(fault);
                    }
                }
            },
            // A step of a later version of the format, which this code does not
            // build.
            _ => {},
        }
    }
    faults
}

/// The outermost group around `place` that the input does not have in the end.
fn group_left_behind(
    place: &ValuePath,
    steps: &[ParameterStep],
    input: &ValidSchema,
) -> Option<ValuePath> {
    std::iter::successors(place.parent(), ValuePath::parent)
        .take_while(|group| !group.is_root())
        .filter_map(|group| place_after(group, steps))
        .filter(|end| input.declares(end) == Declared::No)
        .last()
}

/// What keeps a step from writing `value` at `place`: a field that is not there,
/// that is a secret or that takes a component, also one inside the value.
fn unwritable(place: &ValuePath, value: &Value, input: &ValidSchema) -> Option<UpgradeFault> {
    // `check` refuses data that does not become a value.
    let value = AuthoredValue::from_data(value.clone()).ok()?;
    let (place, declared) = input.undeclared_in(place, &value)?;
    Some(match declared {
        Declared::Secret => UpgradeFault::Secret(place),
        Declared::Use => UpgradeFault::Component(place),
        _ => UpgradeFault::NoField(place),
    })
}

/// Where a value at `place` stands after the later steps, unless one removes it
/// or it is a group that opens because the value in it takes its place.
fn place_after(place: ValuePath, later: &[ParameterStep]) -> Option<ValuePath> {
    later.iter().try_fold(place, |place, step| match step {
        ParameterStep::Move { from, to } => match place.strip_prefix(from) {
            Some(inside) => Some(to.append(&inside)),
            None if from.starts_with(&place) && place.starts_with(to) => None,
            None => Some(place),
        },
        ParameterStep::Remove { path } if place.starts_with(path) => None,
        _ => Some(place),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use nebula_core::Dependencies;
    use nebula_schema::{HasSchema, Property, Schema, UseTarget, field_key};
    use rstest::rstest;

    use super::*;
    use crate::{ActionAdmissionError, ActionDefinition, ActionMetadata, RecordedActionDefinition};

    #[derive(serde::Deserialize)]
    struct Input;

    impl HasSchema for Input {
        fn schema() -> Result<ValidSchema, nebula_schema::ValidationReport> {
            let recipient = Property::object(field_key!("recipient"))
                .property(Property::string(field_key!("address")))
                .property(Property::string(field_key!("name")));
            Schema::builder()
                .property(
                    Property::object(field_key!("message"))
                        .property(Property::string(field_key!("title"))),
                )
                .property(Property::list(field_key!("recipients")).item(recipient))
                .property(Property::string(field_key!("priority")))
                .property(Property::select(field_key!("channels")).multiple())
                .property(Property::file(field_key!("logo")))
                .property(Property::secret(field_key!("token")))
                .property(Property::use_of(
                    field_key!("database"),
                    UseTarget::component("postgres.database"),
                ))
                .property(Property::json(field_key!("extra")))
                .property(
                    Property::mode(field_key!("auth"))
                        .variant(
                            "header",
                            "Header",
                            Property::object(field_key!("header"))
                                .property(Property::string(field_key!("value"))),
                        )
                        .variant(
                            "key",
                            "Key",
                            Property::object(field_key!("key"))
                                .property(Property::string(field_key!("prefix")))
                                .property(Property::secret(field_key!("value"))),
                        ),
                )
                .build()
        }
    }

    struct Send;

    impl crate::Action for Send {
        const KEY: &'static str = "test.send";
        type Input = Input;
        type Output = Value;

        fn metadata() -> ActionMetadata {
            ActionMetadata::new(crate::metadata_name!("Send"), "Sends")
                .with_version(MetadataVersion::new(2, 1, 0))
        }

        fn dependencies() -> &'static Dependencies {
            static DEPENDENCIES: OnceLock<Dependencies> = OnceLock::new();
            DEPENDENCIES.get_or_init(Dependencies::new)
        }
    }

    fn from_1() -> ActionUpgrade {
        ActionUpgrade::from_version(&MetadataVersion::new(1, 4, 0))
    }

    fn admit(metadata: ActionMetadata) -> Result<ActionDefinition, Vec<UpgradeFault>> {
        metadata
            .admit_for::<Send>(ActionKind::Stateless)
            .map_err(faults)
    }

    fn faults(error: ActionAdmissionError) -> Vec<UpgradeFault> {
        let ActionAdmissionError::Package(errors) = error else {
            panic!("another error: {error}");
        };
        let faults = errors.errors().iter().map(|error| match error {
            ActionPackageValidationError::InvalidUpgrade { fault, .. } => fault.clone(),
            other => panic!("another error: {other}"),
        });
        faults.collect()
    }

    fn metadata() -> ActionMetadata {
        <Send as crate::Action>::metadata()
    }

    fn path(pointer: &str) -> ValuePath {
        ValuePath::from_pointer(pointer).unwrap()
    }

    #[test]
    fn an_action_keeps_the_upgrades_of_its_author() {
        let definition = admit(
            metadata()
                .with_upgrade(
                    from_1()
                        .move_value("/subject", "/message/title")
                        .replace_value("/priority", [("p1", "high")])
                        .set_missing("/priority", "normal")
                        .remove("/preview"),
                )
                .with_upgrades([ActionUpgrade::from_version(&MetadataVersion::new(0, 3, 9))]),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(definition.upgrades()).unwrap(),
            serde_json::json!([
                {"from": "1.x", "steps": [
                    {"op": "move", "from": "/subject", "to": "/message/title"},
                    {"op": "replace_value", "path": "/priority", "values": [{"from": "p1", "to": "high"}]},
                    {"op": "set_missing", "path": "/priority", "value": "normal"},
                    {"op": "remove", "path": "/preview"}
                ]},
                {"from": "0.3.x", "steps": []}
            ])
        );
    }

    #[test]
    fn recorded_evidence_has_to_name_the_same_upgrades() {
        let without = admit(metadata()).unwrap();
        let with = admit(metadata().with_upgrade(from_1().remove("/preview"))).unwrap();
        let wire = serde_json::to_string(&with).unwrap();
        let recorded: RecordedActionDefinition = serde_json::from_str(&wire).unwrap();
        assert_eq!(serde_json::to_string(&recorded).unwrap(), wire);
        assert_eq!(recorded.readmit_against(&with).as_ref(), Ok(&with));
        assert!(recorded.readmit_against(&without).is_err());

        // An action without upgrades is recorded as before there were any.
        let wire = serde_json::to_value(&without).unwrap();
        assert_eq!(wire.get("upgrades"), None);
    }

    #[rstest]
    #[case::open_data(from_1().move_value("/headers", "/extra/http/headers"))]
    #[case::a_place_that_a_later_step_moves_on(
        from_1().move_value("/emails", "/swap").move_value("/swap", "/recipients")
            .move_value("/recipients/*", "/recipients/*/address")
    )]
    #[case::a_place_inside_what_a_later_step_moves(
        from_1().set_missing("/old/title", "none").move_value("/old", "/message")
    )]
    #[case::a_place_that_a_later_step_removes(
        from_1().move_value("/old/title", "/message/title").move_value("/x", "/old/x").remove("/old")
    )]
    #[case::a_group_that_opens(from_1().move_value("/priority/level", "/priority"))]
    #[case::a_plain_text_that_became_a_secret(from_1().move_value("/password", "/token"))]
    #[case::a_component_that_moves(from_1().move_value("/db", "/database"))]
    #[case::a_group_in_a_row(from_1().move_value("/recipients/*/person/name", "/recipients/*/name")
        .remove("/recipients/*/person"))]
    #[case::a_group_in_a_group(from_1().move_value("/mail/head/subject", "/message/title").remove("/mail"))]
    #[case::the_choices_of_a_list(from_1().replace_value("/channels/*", [("mail", "email")]))]
    #[case::a_whole_group(from_1().set_missing(
        "/recipients", serde_json::json!([{"address": "ops@example.com", "name": "Ops"}])
    ))]
    #[case::open_data_of_any_shape(from_1().set_missing("/extra", serde_json::json!({"a b": [{"c": 1}]})))]
    #[case::a_file(from_1().set_missing(
        "/logo", serde_json::json!({"$type": "file", "name": "a.png", "url": "https://example.com/a.png"})
    ))]
    #[case::a_file_of_its_own_shape(from_1().set_missing("/logo", serde_json::json!({"any": 1})))]
    #[case::a_choice_that_is_a_record(from_1().set_missing("/channels", serde_json::json!([{"id": 1}])))]
    #[case::a_variant_where_the_field_is_no_secret(from_1().set_missing(
        "/auth", serde_json::json!({"mode": "header", "value": {"value": "nebula"}})
    ))]
    #[case::a_payload_that_one_variant_has(
        from_1().set_missing("/auth/value", serde_json::json!({"prefix": "Bot"}))
    )]
    #[case::a_group_that_opens_when_the_rest_of_it_is_gone(
        from_1().remove("/recipients/*/address/lang")
            .move_value("/recipients/*/address/kind", "/recipients/*/name")
            .move_value("/recipients/*/address/head/text", "/recipients/*/address")
    )]
    fn a_step_leads_to_a_field_in_the_end(#[case] upgrade: ActionUpgrade) {
        assert_eq!(admit(metadata().with_upgrade(upgrade)).map(drop), Ok(()));
    }

    #[rstest]
    #[case::no_field(from_1().move_value("/subject", "/title"), UpgradeFault::NoField(path("/title")))]
    #[case::no_field_in_a_row(
        from_1().set_missing("/recipients/*/kind", "to"), UpgradeFault::NoField(path("/recipients/*/kind"))
    )]
    #[case::a_spelling_of_no_field(
        from_1().replace_value("/format", [("markdown", "md")]), UpgradeFault::NoField(path("/format"))
    )]
    #[case::a_secret(from_1().set_missing("/token", "changeme"), UpgradeFault::Secret(path("/token")))]
    #[case::a_component_that_nobody_chose(
        from_1().set_missing("/database", "main"), UpgradeFault::Component(path("/database"))
    )]
    #[case::a_group_left_behind(
        from_1().move_value("/mail/subject", "/message/title"), UpgradeFault::LeftBehind(path("/mail"))
    )]
    #[case::the_group_around_it_left_behind(
        from_1().move_value("/mail/head/subject", "/message/title").remove("/mail/head"),
        UpgradeFault::LeftBehind(path("/mail"))
    )]
    #[case::a_misspelled_field_in_a_group(
        from_1().set_missing("/message", serde_json::json!({"headline": "x"})), UpgradeFault::NoField(path("/message/headline"))
    )]
    #[case::a_misspelled_field_in_a_row(
        from_1().replace_value("/recipients/*", [("a", serde_json::json!({"mail": "a"}))]),
        UpgradeFault::NoField(path("/recipients/*/mail"))
    )]
    #[case::a_field_of_another_variant(
        from_1().set_missing("/auth", serde_json::json!({"mode": "header", "value": {"prefix": "Bot"}})),
        UpgradeFault::NoField(path("/auth/value/prefix"))
    )]
    #[case::a_secret_in_the_chosen_variant(
        from_1().set_missing("/auth", serde_json::json!({"mode": "key", "value": {"value": "x"}})),
        UpgradeFault::Secret(path("/auth/value/value"))
    )]
    #[case::no_path(from_1().remove("preview"), UpgradeFault::NotAPath("preview".to_owned()))]
    #[case::a_wrong_step(from_1().remove("/recipients/*"), StepFault::Row(path("/recipients/*")).into())]
    #[case::the_same_versions(
        ActionUpgrade::from_version(&MetadataVersion::new(2, 0, 0)),
        UpgradeFault::NotOlder(MetadataVersion::new(2, 1, 0))
    )]
    #[case::newer_versions(
        ActionUpgrade::from_version(&MetadataVersion::new(3, 0, 0)),
        UpgradeFault::NotOlder(MetadataVersion::new(2, 1, 0))
    )]
    fn an_upgrade_that_leads_nowhere_is_refused(
        #[case] upgrade: ActionUpgrade,
        #[case] fault: UpgradeFault,
    ) {
        assert_eq!(
            admit(metadata().with_upgrade(upgrade)).map(drop),
            Err(vec![fault])
        );
    }

    /// Each step is judged by where its value ends, not by where it goes first.
    #[test]
    fn a_step_that_leads_nowhere_takes_the_ones_before_it_along() {
        let upgrade = from_1()
            .move_value("/subject", "/message/title")
            .move_value("/message", "/body");
        assert_eq!(
            admit(metadata().with_upgrade(upgrade)).map(drop),
            Err(vec![
                UpgradeFault::NoField(path("/body/title")),
                UpgradeFault::NoField(path("/body")),
            ])
        );
    }

    #[test]
    fn two_upgrades_from_one_line_are_refused() {
        let other = ActionUpgrade::from_version(&MetadataVersion::new(1, 0, 0));
        assert_eq!(
            admit(metadata().with_upgrade(from_1()).with_upgrade(other)).map(drop),
            Err(vec![UpgradeFault::Repeated])
        );
    }

    #[test]
    fn a_trigger_has_no_parameters_to_upgrade() {
        let error = metadata()
            .with_upgrade(from_1())
            .admit_for::<Send>(ActionKind::Trigger)
            .unwrap_err();
        assert_eq!(faults(error), [UpgradeFault::Trigger]);
    }

    /// Versions before 1.0 promise less, so each minor one is a step of its own.
    #[test]
    fn before_1_0_an_older_minor_version_has_an_upgrade() {
        let from = |minor| ActionUpgrade::from_version(&MetadataVersion::new(0, minor, 3));
        let metadata = metadata().with_version(MetadataVersion::new(0, 5, 0));
        assert_eq!(
            admit(metadata.clone().with_upgrades([from(3), from(4)])).map(drop),
            Ok(())
        );
        assert_eq!(
            admit(metadata.with_upgrade(from(5))).map(drop),
            Err(vec![UpgradeFault::NotOlder(MetadataVersion::new(0, 5, 0))])
        );
    }
}
