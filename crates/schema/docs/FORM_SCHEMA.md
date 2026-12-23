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

Options that are known only at run time come from a source:

```rust
struct Channels;

impl OptionSource for Channels {
    const KEY: &'static str = "chat.channels";
    const SEARCHABLE: bool = true;

    async fn load(context: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        let workspace = context.values.get("workspace").and_then(AuthoredValue::as_str);
        list_channels(workspace, context.filter, context.cursor).await
    }
}

#[derive(Schema, Deserialize)]
struct Message {
    workspace: String,
    #[property(options(source = Channels, depends_on(workspace)))]
    channel: String,
}
```

- It applies to a string or integer field and to `Option` or `Vec` of one. The
  options have values of that same type.
- The options are suggestions. The server accepts a value that is not among
  them, because the list may span pages or change after the choice was made. A
  fixed list of values is `#[field(enum_select)]`.
- `depends_on` names fields of the same record. The source receives those values
  and no others, under their field names, also when the record is embedded in
  another one. A value that is missing or is an expression is left out.
- A secret can neither have options nor be depended on, and a record with
  `depends_on` cannot be a `Vec<T>` item, for the reason conditions cannot.
- The derive registers the source. A type with a schema built by hand registers
  it in `HasSchema::register_loaders`; admission of an action or resource fails
  when a source is missing or two of them share a `KEY`.
- A source works in action inputs and resource configurations. The admission of a
  credential, whose form is filled in before there is anything to load with, and
  of topology settings refuses it.
- A source does not receive credentials yet, so it can list only what is
  reachable without them.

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

A field of `input.type` `json` takes any JSON value, and `null` too unless it is
required. Offer a JSON editor, and leave the key out while the editor is empty.

## Loading options

A `select` with `input.source` gets its options from the server:

```json
{"type": "select", "options": [], "searchable": true, "allow_custom": true,
 "value_type": "string",
 "source": {"loader": "chat.channels", "depends_on": ["/workspace"]}}
```

`POST /orgs/{org}/workspaces/{ws}/actions/{key}/options` loads them for an
action and `.../resource-types/{key}/options` for a resource configuration:

```json
{"field": "/channel", "values": {"workspace": "acme"}, "filter": "gen", "cursor": null}
```

```json
{"options": [{"value": "C1", "label": "general", "disabled": false}], "next_cursor": "2"}
```

- `field` is the JSON Pointer of the value being edited, `/recipients/0/channel`
  in a list row. `values` is the form's current data in the shape it submits.
  Only the values at `depends_on` are used, so sending just those is enough.
- Ask when the user opens the field, and again when a value at `depends_on`
  changes. Keep the chosen value then, and let the user decide.
- Send `filter` only when `searchable` is true. Without it, filter the loaded
  options in the client.
- `next_cursor` is present while there are more options.
- Show a value that is not among the options as it is. It is valid.
- On `429` and `502` offer to try again. The user can still type a value:
  `allow_custom` is always true for a field with a source.
- `value_type` is the JSON type of such a value: send `42`, not `"42"`, when it
  is `integer`. It is absent when the declaration names no type. A listed option
  is valid whatever its type: send its value as it is.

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
