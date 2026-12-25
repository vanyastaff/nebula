//! Moving the parameters of a node to a new version of its action.
//!
//! The author of an action writes down what became of the fields of an older
//! version as a list of [`ParameterStep`]s. [`NodeParameters::upgrade`] applies
//! the list to what a node has stored. Expressions, templates and references
//! move together with the place they fill; their texts are never read or
//! changed.
//!
//! A step names places with a [`ValuePath`] in which `*` stands for every row
//! of a list. A step that does not fit what a node has stored changes nothing
//! there and says so with [`ParameterChange::Keep`]: the form of the new version
//! then shows what is left to do.

use std::borrow::Cow;

use nebula_schema::{FieldKey, ValidSchema, ValidationError, ValuePath, ValueTree};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    parameters::{NodeParameters, ValueSource},
    version_line::VersionLine,
};

/// The parameters of a node, with a source where a value has to be computed.
pub(crate) type SourcedTree = ValueTree<ValueSource>;

/// What became of one field of an action in a newer version.
///
/// # Examples
///
/// ```
/// use nebula_schema::ValuePath;
/// use nebula_workflow::ParameterStep;
///
/// let step: ParameterStep = serde_json::from_str(
///     r#"{"op": "move", "from": "/recipients/*/email", "to": "/recipients/*/address"}"#,
/// )?;
/// assert_eq!(
///     step,
///     ParameterStep::Move {
///         from: ValuePath::from_pointer("/recipients/*/email")?,
///         to: ValuePath::from_pointer("/recipients/*/address")?,
///     }
/// );
/// # Ok::<_, Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum ParameterStep {
    /// The value now stands at another place.
    ///
    /// Groups on the way to the new place are created. A group that the value
    /// leaves stays, also when nothing is left in it. The new place may be
    /// inside the old one (`/email` to `/email/address`), or the old one inside
    /// the new one if the group holds nothing else.
    Move {
        /// The place in the older version.
        from: ValuePath,
        /// The place in the newer version, in the same rows as `from`.
        to: ValuePath,
    },
    /// A value has another spelling.
    ///
    /// The value may stand under another name that its field is read by, once the
    /// group around it is where the newer version has it.
    ReplaceValue {
        /// The place of the value.
        path: ValuePath,
        /// What to write instead of what. Other values stay.
        values: Vec<Replacement>,
    },
    /// A field is new, or its default is another one, and the node must go on
    /// with `value`.
    ///
    /// Only a missing value is written, and only if the group around it is
    /// there. A field that has a value under another name it is read by is not
    /// missing, and the chosen variant of a mode must have the field, with all
    /// that `value` has in it. A node without any parameters stays without: its
    /// input is what the previous node sends.
    SetMissing {
        /// The place of the field.
        path: ValuePath,
        /// Plain data; never an expression.
        value: Value,
    },
    /// The field is gone.
    ///
    /// A value that an earlier step could not bring to its new place stays.
    Remove {
        /// The place in the older version.
        path: ValuePath,
    },
}

/// One pair of [`ParameterStep::ReplaceValue`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Replacement {
    /// The text, number or boolean of the older version. `1` and `1.0` are two
    /// values.
    pub from: Value,
    /// The value of the newer version.
    pub to: Value,
}

/// How the parameters of an older version line of an action become those of the
/// version that says so.
///
/// No steps mean that the form reads the older parameters as they are, and a
/// person only has to agree to the newer version. An older line that the action
/// does not name is another matter: nobody has said what became of its fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParameterUpgrade {
    /// The older versions.
    pub from: VersionLine,
    /// What to do, in this order.
    pub steps: Vec<ParameterStep>,
}

/// Why a [`ParameterStep`] cannot be applied to any parameters.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum StepFault {
    /// A path is empty, begins with a row, or has a segment that is neither a
    /// field key nor `*`.
    #[error("`{0}` is not a path of field keys and `*`")]
    Path(ValuePath),
    /// The two places of a move are not in the same rows, or are one place.
    #[error("a move from `{from}` to `{to}` would not stay in its rows")]
    Rows {
        /// The place in the older version.
        from: ValuePath,
        /// The place in the newer version.
        to: ValuePath,
    },
    /// A step would add or delete whole rows.
    #[error("`{0}` names a row, and a step does not add or delete rows")]
    Row(ValuePath),
    /// No value at all, `null`, a value over the limits, one value to replace
    /// twice, or a list or a group to replace.
    #[error("the values for `{0}` are empty, null, repeated or too large")]
    Values(ValuePath),
}

/// What an upgrade did to one place. It names places and never a value.
///
/// A place where a value is now is one in the parameters after all steps, and a
/// place where it was is one in the parameters before them. If several steps
/// moved one value, this is told as one move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ParameterChange {
    /// The value and the sources in it stand at another place.
    Move {
        /// Where it was.
        from: ValuePath,
        /// Where it is.
        to: ValuePath,
    },
    /// The value has another spelling.
    ReplaceValue {
        /// The place of the value.
        path: ValuePath,
    },
    /// A missing value was written.
    SetMissing {
        /// The place of the value.
        path: ValuePath,
    },
    /// The value is gone.
    Remove {
        /// Where it was.
        path: ValuePath,
    },
    /// The value is gone because the field now holds a secret, and a workflow
    /// does not store one.
    DropSecret {
        /// Where it was.
        path: ValuePath,
    },
    /// A step met a value that it does not fit, and left it as it was.
    Keep {
        /// The place that needs a look.
        path: ValuePath,
        /// What stands in the way.
        reason: KeepReason,
    },
    /// The node has no parameters, so its input is what the previous node sends.
    /// The steps do not change that, and nobody has looked whether it has the
    /// newer form.
    TakesInput,
}

/// Why a step left a value as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum KeepReason {
    /// The value is computed when the node runs, so a step cannot see whether
    /// it still has the older form.
    Computed,
    /// Its new place already has a value, or the field has one under the key,
    /// which is read before this other name.
    Taken,
    /// Its new place is inside something that is not a group of fields.
    NotAGroup,
}

/// The parameters after [`NodeParameters::upgrade`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct UpgradedParameters {
    /// The parameters for the newer version. They may still need a look: the
    /// steps know nothing of the form.
    pub parameters: NodeParameters,
    /// What was done, in the order of the steps.
    pub changes: Vec<ParameterChange>,
}

impl ParameterStep {
    /// The places that the step names.
    pub fn paths(&self) -> impl Iterator<Item = &ValuePath> {
        let (first, second) = match self {
            Self::Move { from, to } => (from, Some(to)),
            Self::ReplaceValue { path, .. }
            | Self::SetMissing { path, .. }
            | Self::Remove { path } => (path, None),
        };
        std::iter::once(first).chain(second)
    }

    /// Check the step by itself, without the form it leads to.
    ///
    /// # Errors
    ///
    /// The first [`StepFault`].
    pub fn check(&self) -> Result<(), StepFault> {
        if let Some(path) = self.paths().find(|path| !is_a_place(path)) {
            return Err(StepFault::Path(path.clone()));
        }
        match self {
            // Seen from the other place, each `*` must still be one: then both
            // have the same rows, and a move never changes how many a list has.
            Self::Move { from, to } => {
                let keeps_its_rows = |one: &ValuePath, other: &ValuePath| {
                    one.seen_from(other).is_some_and(|seen| *seen == *one)
                };
                (from != to && keeps_its_rows(from, to) && keeps_its_rows(to, from))
                    .then_some(())
                    .ok_or_else(|| StepFault::Rows {
                        from: from.clone(),
                        to: to.clone(),
                    })
            },
            Self::ReplaceValue { path, values } => {
                let scalar = |value: &Value| {
                    matches!(value, Value::Bool(_) | Value::Number(_) | Value::String(_))
                };
                let sound = values.iter().enumerate().all(|(at, pair)| {
                    scalar(&pair.from)
                        && can_be_written(&pair.to)
                        && values[..at].iter().all(|before| before.from != pair.from)
                });
                (sound && !values.is_empty())
                    .then_some(())
                    .ok_or_else(|| StepFault::Values(path.clone()))
            },
            Self::SetMissing { path, .. } | Self::Remove { path } if is_a_row(path) => {
                Err(StepFault::Row(path.clone()))
            },
            Self::SetMissing { path, value } if !can_be_written(value) => {
                Err(StepFault::Values(path.clone()))
            },
            Self::SetMissing { .. } | Self::Remove { .. } => Ok(()),
        }
    }

    fn apply(&self, tree: &mut SourcedTree, form: &ValidSchema, changes: &mut Changes) {
        match self {
            Self::Move { from, to } => {
                for place in places(tree, from, None, changes) {
                    // `check` refuses the pairs that have no such place.
                    let Some(to) = to.seen_from(&place).map(Cow::into_owned) else {
                        continue;
                    };
                    match move_value(tree, form, &place, &to) {
                        Ok(()) => changes.moved(place, to),
                        Err(reason) => changes.keep(place, reason),
                    }
                }
            },
            Self::ReplaceValue { path, values } => {
                for place in places(tree, path, Some(form), changes) {
                    let Some(value) = tree.get_path_mut(&place) else {
                        continue;
                    };
                    if matches!(value, ValueTree::Expression(_)) {
                        changes.keep(place, KeepReason::Computed);
                        continue;
                    }
                    let new = value.as_literal().and_then(|old| {
                        let pair = values.iter().find(|pair| pair.from == *old)?;
                        SourcedTree::from_data(pair.to.clone()).ok()
                    });
                    if let Some(new) = new {
                        *value = new;
                        changes.push(ParameterChange::ReplaceValue { path: place });
                    }
                }
            },
            Self::SetMissing { path, value } => {
                let Some((group, key)) = split_last(path) else {
                    return;
                };
                for place in places(tree, &group, Some(form), changes) {
                    if form.alias_beside(tree, &place.push(&key)).is_some() {
                        continue;
                    }
                    match tree.get_path_mut(&place) {
                        Some(ValueTree::Object(fields)) if !fields.contains_key(&key) => {
                            // `check` refuses data that does not become a tree.
                            if let Ok(value) = SourcedTree::from_data(value.clone()) {
                                fields.insert(key.clone(), value);
                                changes.push(ParameterChange::SetMissing {
                                    path: place.push(&key),
                                });
                            }
                        },
                        Some(ValueTree::Expression(_)) => {
                            changes.keep(place, KeepReason::Computed);
                        },
                        _ => {},
                    }
                }
            },
            Self::Remove { path } => {
                for place in places(tree, path, None, changes) {
                    if !changes.keeps_a_part_of(&place) && take(tree, &place).is_some() {
                        changes.removed(place);
                    }
                }
            },
        }
    }
}

impl NodeParameters {
    /// Bring the parameters of an older version of an action to the form of a
    /// newer one.
    ///
    /// The result has the same sources as before, each at the place of the value
    /// it fills, except those that a [`Remove`](ParameterStep::Remove) took away.
    /// Whether it fits the new form is for the form to say. The steps ask `form`
    /// only by which other names a field is read, and which fields the chosen
    /// variant of a mode has.
    ///
    /// Parameters that are empty stay empty. The input of such a node is what the
    /// previous node sent, and a value written into it would put an end to that.
    ///
    /// # Errors
    ///
    /// A [`ValidationError`] when the data is over the limits of a value.
    pub fn upgrade(
        self,
        steps: &[ParameterStep],
        form: &ValidSchema,
    ) -> Result<UpgradedParameters, ValidationError> {
        if self.is_empty() || steps.is_empty() {
            return Ok(UpgradedParameters {
                parameters: self,
                changes: Vec::new(),
            });
        }
        let mut tree = self.into_tree()?;
        let mut changes = Changes(Vec::new());
        for step in steps {
            step.apply(&mut tree, form, &mut changes);
        }
        changes.look_again(&mut tree, form);
        Ok(UpgradedParameters {
            parameters: Self::from_tree(tree),
            changes: changes.0,
        })
    }
}

/// What the steps did so far. Several steps may meet the same obstacle, which
/// is told once.
struct Changes(Vec<ParameterChange>);

impl Changes {
    fn push(&mut self, change: ParameterChange) {
        self.0.push(change);
    }

    fn keep(&mut self, path: ValuePath, reason: KeepReason) {
        let change = ParameterChange::Keep { path, reason };
        if !self.0.contains(&change) {
            self.0.push(change);
        }
    }

    /// Whether an earlier step was to bring the value at `place`, or something
    /// in it, elsewhere and could not.
    fn keeps_a_part_of(&self, place: &ValuePath) -> bool {
        self.0.iter().any(|change| match change {
            ParameterChange::Keep { path, .. } => {
                path.starts_with(place) || place.starts_with(path)
            },
            _ => false,
        })
    }

    /// Where the value that is now at `place` was before the steps, if it came
    /// there in a group that was moved.
    fn origin(&self, place: ValuePath) -> ValuePath {
        let groups = self.0.iter().filter_map(|change| match change {
            ParameterChange::Move { from, to } => Some((Some(from), to)),
            ParameterChange::SetMissing { path } => Some((None, path)),
            _ => None,
        });
        let around = groups
            .filter(|(_, now)| place.starts_with(now))
            .max_by_key(|(_, now)| now.depth());
        match around {
            Some((Some(from), now)) => place
                .strip_prefix(now)
                .map_or_else(|| place.clone(), |inside| from.append(&inside)),
            _ => place,
        }
    }

    /// A value went from `from` to `to`, with everything that was told of it.
    fn moved(&mut self, from: ValuePath, to: ValuePath) {
        let was = self.origin(from.clone());
        let mut is_on_its_way = false;
        for change in &mut self.0 {
            let is_move = matches!(change, ParameterChange::Move { .. });
            if let Some(place) = place_now(change)
                && let Some(inside) = place.strip_prefix(&from)
            {
                is_on_its_way |= is_move && inside.is_root();
                *place = to.append(&inside);
            }
        }
        if !is_on_its_way {
            self.push(ParameterChange::Move { from: was, to });
        }
    }

    /// The value at `place` is gone, with everything that was done in it.
    fn removed(&mut self, place: ValuePath) {
        let was = self.origin(place.clone());
        let mut was_there = true;
        for change in std::mem::take(&mut self.0) {
            let mut change = change;
            let inside = place_now(&mut change).and_then(|now| now.strip_prefix(&place));
            let Some(inside) = inside else {
                self.0.push(change);
                continue;
            };
            match change {
                ParameterChange::Move { from, .. } => {
                    was_there &= !inside.is_root();
                    self.0.push(ParameterChange::Remove { path: from });
                },
                ParameterChange::SetMissing { .. } => was_there &= !inside.is_root(),
                _ => {},
            }
        }
        if was_there {
            self.0.push(ParameterChange::Remove { path: was });
        }
    }

    /// Compare what the steps wrote with the form, which knows the places only now
    /// that every group is where it belongs.
    ///
    /// A field that only another variant of a mode has must not get a default, and
    /// neither must one that has a value under another name.
    fn look_again(&mut self, tree: &mut SourcedTree, form: &ValidSchema) {
        let (mut moved, mut written) = (Vec::new(), Vec::new());
        for change in &self.0 {
            match change {
                ParameterChange::Move { to, .. } => moved.push(to.clone()),
                ParameterChange::SetMissing { path } => written.push(path.clone()),
                _ => {},
            }
        }
        // A default in a group that is a default itself comes after it.
        for place in written.iter().rev() {
            let holds_a_value = moved.iter().any(|to| to.starts_with(place));
            if !holds_a_value
                && (form.alias_beside(tree, place).is_some()
                    || !form.declares_value_at(tree, place))
            {
                take(tree, place);
                self.0.retain_mut(|change| {
                    place_now(change).is_none_or(|now| !now.starts_with(place))
                });
            }
        }
        for place in moved {
            if let Some(hidden) = form.alias_beside(tree, &place) {
                self.keep(hidden, KeepReason::Taken);
            }
        }
    }
}

/// Where the value of a change is, unless it is gone.
fn place_now(change: &mut ParameterChange) -> Option<&mut ValuePath> {
    match change {
        ParameterChange::Move { to: place, .. }
        | ParameterChange::ReplaceValue { path: place }
        | ParameterChange::SetMissing { path: place }
        | ParameterChange::Keep { path: place, .. } => Some(place),
        ParameterChange::Remove { .. }
        | ParameterChange::DropSecret { .. }
        | ParameterChange::TakesInput => None,
    }
}

/// Whether a step may name the path: field keys and rows, a field first.
fn is_a_place(path: &ValuePath) -> bool {
    let mut segments = path.segments();
    segments
        .next()
        .is_some_and(|first| FieldKey::new(first).is_ok())
        && segments.all(|segment| segment == ValuePath::SAME_ROW || FieldKey::new(segment).is_ok())
}

/// Whether a step may write the value: `null` says nothing, and data over the
/// limits of a value cannot be read again.
fn can_be_written(value: &Value) -> bool {
    !value.is_null() && SourcedTree::from_data(value.clone()).is_ok()
}

fn is_a_row(path: &ValuePath) -> bool {
    path.last_segment()
        .is_some_and(|last| last == ValuePath::SAME_ROW)
}

fn split_last(path: &ValuePath) -> Option<(ValuePath, String)> {
    Some((path.parent()?, path.last_segment()?.into_owned()))
}

/// The places of `tree` that `pattern` means, each row of a list by itself.
///
/// The steps cannot look into a value that is computed when the node runs. Such
/// a value above a place is told as kept. A step for a field of `form` finds it
/// under its other names too.
fn places(
    tree: &SourcedTree,
    pattern: &ValuePath,
    form: Option<&ValidSchema>,
    changes: &mut Changes,
) -> Vec<ValuePath> {
    let mut found = vec![(tree, ValuePath::root())];
    for segment in pattern.segments() {
        let mut next = Vec::with_capacity(found.len());
        for (value, place) in found {
            match value {
                ValueTree::Object(fields) => {
                    let mut here = place.push(&segment);
                    let mut field = fields.get(segment.as_ref());
                    if field.is_none()
                        && let Some(other) = form.and_then(|form| form.alias_beside(tree, &here))
                    {
                        field = tree.get_path(&other);
                        here = other;
                    }
                    next.extend(field.map(|field| (field, here)));
                },
                ValueTree::List(rows) if segment == ValuePath::SAME_ROW => {
                    let rows = rows.iter().enumerate();
                    next.extend(rows.map(|(row, value)| (value, place.push(row.to_string()))));
                },
                ValueTree::Expression(_) => changes.keep(place, KeepReason::Computed),
                ValueTree::List(_)
                | ValueTree::Literal(_)
                | ValueTree::Secret(_)
                | ValueTree::Use(_) => {},
            }
        }
        found = next;
    }
    found.into_iter().map(|(_, place)| place).collect()
}

/// Move one value. Nothing has changed when there is a reason not to.
fn move_value(
    tree: &mut SourcedTree,
    form: &ValidSchema,
    from: &ValuePath,
    to: &ValuePath,
) -> Result<(), KeepReason> {
    if let Some(inside) = to.strip_prefix(from) {
        wrap(tree, from, &inside);
        return Ok(());
    }
    if let Some(inside) = from.strip_prefix(to) {
        return unwrap(tree, from, to, &inside);
    }
    let missing = groups_missing_before(tree, form, to, from)?;
    let Some(value) = take(tree, from) else {
        return Ok(());
    };
    // The place was looked at above: the last group that exists is an object
    // without the next key.
    let segments: Vec<_> = to.segments().collect();
    let (there, new) = segments.split_at(segments.len() - 1 - missing);
    if let Some(ValueTree::Object(fields)) = tree.get_path_mut(&ValuePath::from_segments(there))
        && let Some((key, inside)) = new.split_first()
    {
        fields.insert(key.to_string(), nested(value, inside));
    }
    Ok(())
}

/// How many groups have to be created on the way to `place`, which must have no
/// value yet, also not under another name. The value for it may come out of a
/// group that has such a name.
fn groups_missing_before(
    tree: &SourcedTree,
    form: &ValidSchema,
    place: &ValuePath,
    from: &ValuePath,
) -> Result<usize, KeepReason> {
    let mut around = tree;
    let mut here = ValuePath::root();
    let mut left = place.depth();
    for segment in place.segments() {
        left -= 1;
        around = match around {
            ValueTree::Object(fields) => {
                let Some(field) = fields.get(segment.as_ref()) else {
                    let other = form.alias_beside(tree, &here.push(&segment));
                    return match other.filter(|other| !from.starts_with(other)) {
                        Some(_) => Err(KeepReason::Taken),
                        None => Ok(left),
                    };
                };
                field
            },
            // A move stays in its rows, so the row is there.
            ValueTree::List(_) => {
                let row = ValuePath::single(&segment);
                around.get_path(&row).ok_or(KeepReason::NotAGroup)?
            },
            ValueTree::Expression(_) => return Err(KeepReason::Computed),
            ValueTree::Literal(_) | ValueTree::Secret(_) | ValueTree::Use(_) => {
                return Err(KeepReason::NotAGroup);
            },
        };
        here = here.push(&segment);
    }
    Err(KeepReason::Taken)
}

/// `/email` to `/email/address`.
fn wrap(tree: &mut SourcedTree, place: &ValuePath, inside: &ValuePath) {
    if let Some(value) = tree.get_path_mut(place) {
        let old = std::mem::replace(value, SourcedTree::object());
        *value = nested(old, &inside.segments().collect::<Vec<_>>());
    }
}

/// `/message/text` to `/message`, if the message holds nothing but its text.
fn unwrap(
    tree: &mut SourcedTree,
    from: &ValuePath,
    to: &ValuePath,
    inside: &ValuePath,
) -> Result<(), KeepReason> {
    let mut around = tree.get_path(to);
    for segment in inside.segments() {
        around = match around {
            Some(ValueTree::Object(fields)) if fields.len() == 1 => fields.get(segment.as_ref()),
            _ => return Err(KeepReason::Taken),
        };
    }
    if let Some(value) = take(tree, from)
        && let Some(group) = tree.get_path_mut(to)
    {
        *group = value;
    }
    Ok(())
}

/// `value` inside one group for each segment.
fn nested(value: SourcedTree, segments: &[Cow<'_, str>]) -> SourcedTree {
    segments.iter().rev().fold(value, |value, key| {
        let mut group = SourcedTree::object();
        if let ValueTree::Object(fields) = &mut group {
            fields.insert(key.to_string(), value);
        }
        group
    })
}

fn take(tree: &mut SourcedTree, place: &ValuePath) -> Option<SourcedTree> {
    let (group, key) = split_last(place)?;
    match tree.get_path_mut(&group)? {
        ValueTree::Object(fields) => fields.shift_remove(&key),
        _ => None,
    }
}

#[cfg(test)]
#[path = "upgrade_tests.rs"]
mod tests;
