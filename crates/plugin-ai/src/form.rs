//! A [`FormDesign`] as the JSON schema a model is given.

use nebula_schema::{
    DesignedField, DesignedKind, FormDesign,
    form_design::{MAX_DESIGNED_LONG_TEXT_CHARS, MAX_DESIGNED_TEXT_CHARS},
};
use serde_json::{Map, Value, json};

/// The schema of an answer that [`FormDesign::read`] takes.
///
/// It keeps to what every service understands: types, `enum`, `anyOf` with
/// `null`, every field required, no other fields. The services refuse or ignore
/// limits and formats, so those are part of the description. What the model
/// makes of them is checked afterwards.
pub(crate) fn json_schema(design: &FormDesign) -> Value {
    let properties: Map<String, Value> = design
        .fields()
        .iter()
        .map(|field| (field.name.clone(), field_schema(field)))
        .collect();
    let names: Vec<&str> = design
        .fields()
        .iter()
        .map(|field| field.name.as_str())
        .collect();
    json!({
        "type": "object",
        "properties": properties,
        "required": names,
        "additionalProperties": false,
    })
}

fn field_schema(field: &DesignedField) -> Value {
    let value = match field.kind {
        DesignedKind::Integer => json!({"type": "integer"}),
        DesignedKind::Number => json!({"type": "number"}),
        DesignedKind::Boolean => json!({"type": "boolean"}),
        DesignedKind::Choice => {
            let values: Vec<&str> = field
                .options
                .iter()
                .map(|option| option.value.as_str())
                .collect();
            json!({"type": "string", "enum": values})
        },
        // Text, a date, a decimal, and whatever kind is added: a form takes
        // text for it, and the check says what is wrong with it.
        _ => json!({"type": "string"}),
    };
    let description = Value::String(describe(field));
    if field.required {
        let mut value = value;
        value["description"] = description;
        value
    } else {
        json!({"anyOf": [value, {"type": "null"}], "description": description})
    }
}

/// What a person would see beside the field, and its limits in words.
fn describe(field: &DesignedField) -> String {
    let mut parts = vec![sentence(&field.label)];
    parts.extend(field.help.as_deref().map(sentence));
    match field.kind {
        DesignedKind::Date => parts.push("A date as YYYY-MM-DD.".to_owned()),
        DesignedKind::Decimal => {
            parts.push("A decimal number as text, such as \"12.50\".".to_owned());
        },
        DesignedKind::Text => parts.push("One line of text.".to_owned()),
        DesignedKind::Integer | DesignedKind::Number => {
            let min = field.min.as_ref().map(|min| format!("At least {min}."));
            let max = field.max.as_ref().map(|max| format!("At most {max}."));
            parts.extend([min, max].into_iter().flatten());
        },
        DesignedKind::Choice => {
            for option in &field.options {
                if option.label != option.value {
                    parts.push(format!("\"{}\": {}.", option.value, option.label.trim()));
                }
            }
        },
        _ => {},
    }
    let longest = match field.kind {
        DesignedKind::Text => Some(MAX_DESIGNED_TEXT_CHARS),
        DesignedKind::LongText => Some(MAX_DESIGNED_LONG_TEXT_CHARS),
        _ => None,
    };
    if let Some(longest) = longest {
        let own = field.max_length.map_or(longest, |own| own as usize);
        parts.push(format!("At most {} characters.", own.min(longest)));
    }
    if !field.required {
        parts.push("null if it is not known.".to_owned());
    }
    parts.join(" ")
}

fn sentence(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() || text.ends_with(['.', '!', '?', ':', ';']) {
        text.to_owned()
    } else {
        format!("{text}.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_form_is_told_in_words_every_service_knows() {
        let mut amount = DesignedField::new("amount", "Amount", DesignedKind::Integer).required();
        amount.min = Some(1.into());
        amount.max = Some(9.into());
        let mut note = DesignedField::new("note", "Note", DesignedKind::Text);
        note.max_length = Some(20);
        note.help = Some("For the accountant".to_owned());
        let urgency = DesignedField::new("urgency", "How urgent?", DesignedKind::Choice)
            .option("high", "Today")
            .option("low", "low");
        let design = FormDesign::new([
            amount,
            note,
            urgency,
            DesignedField::new("due", "Due", DesignedKind::Date).required(),
            DesignedField::new("sum", "Sum", DesignedKind::Decimal).required(),
            DesignedField::new("paid", "Paid", DesignedKind::Boolean).required(),
        ]);
        assert_eq!(
            json_schema(&design),
            json!({
                "type": "object",
                "properties": {
                    "amount": {"type": "integer", "description": "Amount. At least 1. At most 9."},
                    "note": {
                        "anyOf": [{"type": "string"}, {"type": "null"}],
                        "description": "Note. For the accountant. One line of text. At most 20 characters. null if it is not known.",
                    },
                    "urgency": {
                        "anyOf": [{"type": "string", "enum": ["high", "low"]}, {"type": "null"}],
                        "description": "How urgent? \"high\": Today. null if it is not known.",
                    },
                    "due": {"type": "string", "description": "Due. A date as YYYY-MM-DD."},
                    "sum": {"type": "string", "description": "Sum. A decimal number as text, such as \"12.50\"."},
                    "paid": {"type": "boolean", "description": "Paid."},
                },
                "required": ["amount", "note", "urgency", "due", "sum", "paid"],
                "additionalProperties": false,
            })
        );
    }
}
