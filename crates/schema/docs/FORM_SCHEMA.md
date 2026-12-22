# Form schema

`ValidSchema::form()` describes a credential, action or resource configuration
as a form. A client draws it without knowing the Rust type behind it.

It is a projection of the admitted schema. The server validates every submitted
value against the schema itself, never against this document.

| Need | Use |
|---|---|
| Draw a form, show and hide fields | `ValidSchema::form()` |
| Validate or generate types with generic tooling | `ValidSchema::json_schema()` |

JSON Schema has no field order, groups, widgets or conditions a form can act on,
so the two exports stay separate and are versioned separately.

## Authoring

```rust
use nebula_schema::Schema;

#[derive(Schema)]
#[schema(condition(custom, eq(field(preset), "custom")))]
struct Delivery {
    #[property(display(label = "Preset", group = "Delivery"))]
    preset: String,
    #[property(
        display(label = "Template", widget = textarea, visible_when(condition(custom))),
        input(required_when(condition(custom))),
        validate(length(max = 4000))
    )]
    template: Option<String>,
}
```

- `visible_when(C)` and `required_when(C)` need an `Option<T>` field, because
  the value is absent while the condition does not hold.
- Visibility never waives validation. A field that must be filled when shown
  declares both conditions.
- `C` reads the record's own fields with `field(name)`; `name` is the Rust
  field, and the document carries the wire key. `root("..")` is refused.
- The condition follows the record. Embedded as `delivery`, the example reads
  `/delivery/preset`; as a union payload it reads the payload's `preset`.
- A record with conditions cannot be a `Vec<T>` item: one condition has one
  address and a list has one value per row. Construction fails with
  `schema.condition.list_item`.
- The definition graph shares a record between use sites, so it cannot hold a
  record-local condition. An inbound graph of such a type fails with
  `schema.type.conditional_field` instead of publishing the field as optional.

A choice that brings its own fields is an enum:

```rust
#[derive(Schema, Deserialize)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
enum Auth {
    #[property(display(label = "No auth"))]
    None,
    Bearer {
        #[property(display(label = "Token"), input(secret))]
        token: ApiToken,
    },
}

#[derive(Schema, Deserialize)]
struct Request {
    #[property(display(label = "Authorization"))]
    auth: Auth,
}
```

- The field becomes an input of type `mode`. The tagging is fixed because a mode
  submits `{"mode": "bearer", "value": {"token": ..}}`; an enum with another
  tagging fails construction with `derive.unsupported_nested_tagging`.
- `Option<Auth>` makes the choice optional and `Vec<Auth>` a list of choices. A
  `Vec` item cannot declare conditions, as above.
- An enum that is the whole input may keep any external or adjacent tagging.

## Document

```json
{
  "version": 1,
  "root": {
    "kind": "fields",
    "fields": [
      {
        "key": "template",
        "label": "Template",
        "visible": {"when": {"op": "eq", "path": "/preset", "value": "custom"}},
        "required": {"when": {"op": "eq", "path": "/preset", "value": "custom"}},
        "expression": "allowed",
        "constraints": {"max_length": 4000},
        "input": {"type": "string", "hint": "text", "widget": "multiline"}
      }
    ]
  }
}
```

`root.kind` is `fields`, `choice`, `value`, `none` (submit `null`) or `any`
(offer a JSON editor). A `choice` names how the chosen variant is written:

| `tagging` | Variant with a payload | Variant without one |
|---|---|---|
| `"external"` | `{"<key>": payload}` | `"<key>"` |
| `{"adjacent": {"tag": t, "content": c}}` | `{t: "<key>", c: payload}` | `{t: "<key>"}` |

A field of `input.type` `mode` always submits `{"mode": "<key>", "value": payload}`.

## Client rules

1. Keep the order of `fields` and `variants`.
2. `default` is a value to prefill *and submit*; the server does not fill it in.
3. Condition paths are JSON Pointers over the submitted value. A missing value
   satisfies only `ne` and `empty`. If a referenced value is an expression, its
   result is unknown, so show the field.
4. `required` holds whether or not the field is shown. Submit a hidden field
   only while it is required, with the value already entered or its `default`.
   If it has neither, name the missing field: the server will refuse the form.
5. `server_rules: true`, on the document or on a field, means the server checks
   something the document does not describe. A locally valid form can be
   rejected, so show the server's field errors.
6. `constraints.format` is a server check, not a hint. `url` is narrower than
   URL syntax: it takes `http://` or `https://` and needs a dot in the host, so
   `http://localhost` is refused. `email` takes `name@host`.
7. Offer an expression editor only where `expression` is `allowed` or
   `required`. The API serves credential and resource forms through
   `FormSchema::literal_only()`: both store literal data, so an expression typed
   there would be kept as text.
8. Mask `secret` inputs. The document never contains a default or accepted
   values for a field that is a secret or contains one.
9. Fall back to a JSON editor for an unknown `input.type` or `root.kind`, and
   treat a condition with an unknown `op` like one whose result is unknown.

## Compatibility

`version` is `FORM_SCHEMA_VERSION`. Adding an optional member or a new
`input.type`, `op` or constraint keeps the version, because of rule 9. Removing
or reinterpreting anything raises it.

`form()` returns `FormExportError` for historical policy, an unknown property
kind, and a condition or dependency with no address in the submitted value, for
example a test of which externally tagged variant was chosen.
