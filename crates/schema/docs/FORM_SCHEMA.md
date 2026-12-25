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
  field, and the document carries the wire key. `root("..")` is refused;
  a condition that reads the record around this one goes into its
  [`within(..)`](#conditions-on-the-fields-of-a-nested-struct).
- The condition follows the record. Embedded as `delivery`, the example reads
  `/delivery/preset`; as a union payload it reads the payload's `preset`.
- The compared value has to be one that the field can hold: an option of a closed
  select, a variant of a mode, or a value of the field's type. Construction fails
  with `rule.impossible_value` otherwise.
- As the item of a `Vec<T>`, every row reads itself. The document says
  `/deliveries/*/preset`, where `*` is the row of the field, and an error names
  the row: `/deliveries/1/template`. In a schema built by hand such a path from
  a field outside the list fails construction with `rule.outside_row`.

### Conditions on the fields of a nested struct

A struct does not know the records that hold it. So the outer record says when a
field inside depends on one of its own, as options often depend on the model:

```rust
#[derive(Schema)]
struct ChatOptions {
    temperature: Option<f64>,
    reasoning_effort: Option<String>,
}

#[derive(Schema)]
#[schema(condition(reasons, one_of(field(model), ["o3", "o4-mini"])))]
struct Chat {
    model: String,
    #[property(within(
        temperature(display(visible_when(not(condition(reasons))))),
        reasoning_effort(
            display(visible_when(condition(reasons))),
            input(required_when(condition(reasons)))
        )
    ))]
    options: ChatOptions,
}
```

- `within(..)` names a field of the struct by its Rust name and takes only
  `visible_when(C)` and `required_when(C)`. `C` reads the fields of the outer
  record, by `field(name)` or a named condition.
- The field keeps its own conditions, and both have to hold. One that is required
  under a condition of its own needs `required_when(C)` here next to
  `visible_when(C)`, or it would be required while it is hidden.
- The field may hold the struct itself, or an `Option`, `Patch` or `Vec` of it. In
  a list every row reads the same outer field.
- A name that the struct does not have, and a field that is always required or
  always hidden, are compile errors. So is a field of a struct flattened into it.
- It reaches the fields of that struct, not those of a struct inside it.
- The struct keeps one schema of its own; another record may use it with other
  conditions, or with none.

### Rules between fields

What must hold between the fields of a record is a rule of the record:

```rust
#[derive(Schema)]
#[schema(
    at_least_one(subject, body),
    exactly_one(file, url, message = "Give a file or a link"),
    rule(
        any(ne(field(kind), "internal"), empty(field(url))),
        message = "An internal message has no link"
    )
)]
struct Message {
    kind: String,
    subject: Option<String>,
    body: Option<String>,
    file: Option<String>,
    url: Option<String>,
}
```

- `at_least_one`, `exactly_one` and `at_most_one` take two or more fields and
  count those that have a value. `null`, `""` and `[]` are no value; `false` and
  `0` are. A field that is always required does not belong there, and
  construction fails with `rule.always_filled`.
- `before(start, end)` wants each value to come before the next one, and
  `ordered(least, most)` lets them be equal. A field without a value is passed
  over. The fields must be numbers, or texts with one
  [format](#dates-times-and-exact-numbers) other than `uuid`; construction fails
  with `rule.no_order` otherwise. Values are compared as what they stand for: an
  instant with its offset, a duration by its length, `"9"` before `"10"`.
- `rule(C)` says what must hold, in the grammar of conditions with `set(field(x))`
  and `empty(field(x))`. It needs a `message`, the text for the person; the
  others have one of their own when you leave it out.
- The rules follow the record as its conditions do: into a field, a list row and
  the payload of a union. An enum takes them on a variant with named fields. They
  are not checked where an optional record is left out.
- A violation has the path of the record, not of one of the fields, and the name
  of the rule as its code, such as `at_least_one` or `before`.

### Choices, changes, shared fields and lists

A choice from a fixed list is an enum whose variants carry nothing:

```rust
#[derive(EnumSelect, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Priority {
    #[property(display(label = "Can wait", description = "Within a week"))]
    Low,
    Urgent,
}

#[derive(Schema, Deserialize)]
struct Ticket {
    priority: Priority,
    #[property(display(widget = radio), input(default = "low"))]
    escalate_to: Priority,
    #[property(validate(items(max = 2)))]
    notify_on: Vec<Priority>,
}
```

- The type says that the field is a `select`, so it needs no attribute. A `Vec` is
  a select with several answers, `Option<Priority>` one without an answer.
- An option has the value that serde writes for the variant: `rename`,
  `rename_all`, else the name as it stands. `#[serde(skip)]` leaves a variant out.
- The server refuses any other value with `option.invalid`. Expressions are
  forbidden unless the field says `input(expressions = allowed)`.
- A type with a `HasSchema` written by hand is a choice when it sets `CHOICES`.

A choice that brings its own fields is an enum too:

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
- `Option<Auth>` makes the choice optional and `Vec<Auth>` a list of choices.
- An enum that is the whole input may keep any external or adjacent tagging.

An action that updates a record needs three answers for a value: leave it, clear
it or write a new one. An empty input could mean any of them, so `Patch<T>` asks:

```rust
#[derive(Schema, Deserialize)]
#[schema(at_least_one(title, due, message = "Change something"))]
struct UpdateIssue {
    id: String,
    #[property(display(label = "Title"), validate(length(max = 80)))]
    title: Patch<String>,
    due: Patch<NaiveDate>,
}
```

| Answer | Submitted | The action reads |
|---|---|---|
| Leave it | no key | `Patch::Keep` |
| Write a new value | `{"mode": "set", "value": "Fix login"}` | `Patch::Set("Fix login")` |
| Clear it | `{"mode": "clear"}` | `Patch::Clear` |

- The form gets an optional input of type `mode` with the variants `set` and
  `clear`. `label`, `description`, `group`, `hidden`, `required` and the conditions
  describe the choice; everything else in `#[property(..)]` describes the new
  value, as it would for a plain `T`: a secret, a record, a list, a select, a file.
- The new value is required. `null`, `""` and `[]` are refused there, so an
  expression that finds nothing fails the node and does not clear the value.
- The counting rules, `set(field(x))` and `empty(field(x))` ask whether there is a
  change, and clearing is one. Any other condition, `before` and `ordered` read the
  new value.
- `into_change()` gives the member of a JSON body in which a missing key keeps the
  value and `null` clears it.
- Use `Option<T>` for a value that can be replaced and not cleared, and
  `Patch<Vec<T>>` to replace a list as a whole. `Option<Patch<T>>`,
  `Patch<Option<T>>` and `Vec<Patch<T>>` are compile errors.

Fields that several actions share are written once and flattened into each:

```rust
#[derive(Schema, Deserialize)]
#[schema(ordered(page, last_page))]
struct Paging {
    #[property(display(label = "Page", group = "Pages"), validate(range(1..)))]
    page: u32,
    last_page: Option<u32>,
}

#[derive(Schema, Deserialize)]
struct ListIssues {
    team: String,
    #[serde(flatten)]
    paging: Paging,
}
```

- The form, the stored value and the server see `team`, `page` and `last_page` in
  one record, as if `ListIssues` had declared all three. The labels, conditions,
  rules and option sources of the shared fields come along.
- A key of two structs is a compile error, also when it is an alias or a reserved
  key in one of them. A flattened struct may flatten others.
- The struct must derive `Schema` and have named fields. An enum, `Option<Paging>`
  and an open set of keys, such as `serde_json::Value`, are compile errors.
- Conditions and rules read the fields of their own struct only. Declare a field in
  the outer struct when a condition there needs it.
- A flattened struct cannot hold a secret, and construction fails with
  `derive.flattened_secret`: serde would copy the secret into memory that is not
  erased. Declare the secret in the outer struct.
- Without `#[serde(flatten)]` the struct is a field of its own, with its own key.

Pairs of a name and a value, such as headers or variables, are a list:

```rust
#[derive(Schema, Deserialize)]
struct Header {
    name: String,
    value: String,
}

#[derive(Schema, Deserialize)]
struct Request {
    #[property(display(widget = key_value), validate(unique_by(name)))]
    headers: Vec<Header>,
}
```

- `widget = key_value` needs an item with two fields: the text of the key first,
  the value second, of any type. Construction fails with `widget.key_value_item`
  otherwise. The value stays a list, so it keeps the order and may repeat a key.
- `unique_by(key)` works on any list of records and refuses two items with the
  same value at that key, written as it is submitted. Leave it out where a key
  may repeat, as a header may.

Rules for each item of a list go into `each(..)`, next to those of the list:

```rust
#[derive(Schema, Deserialize)]
struct Issue {
    #[property(validate(items(max = 10), each(length(min = 1, max = 50))))]
    labels: Vec<String>,
    #[property(validate(max_bytes = 256))]
    title: String,
}
```

- `each(..)` takes the rules of a text or a number. A record states the rules of
  its own fields.
- `length` counts characters and `max_bytes` counts bytes of UTF-8, as many
  services do: a Cyrillic letter takes two and an emoji four.

### Dates, times and exact numbers

JSON has neither dates nor exact numbers, so they travel as text with one strict
spelling. A date type of `chrono` brings its format along, and `format` names it
for a `String`:

```rust
#[derive(Schema, Deserialize)]
struct Invoice {
    due: NaiveDate,
    remind: Option<DateTime<Utc>>,
    #[property(validate(format = decimal))]
    total: String,
}
```

| `format` | Accepted | Refused | From the type |
|---|---|---|---|
| `date` | `2026-12-23` | `23.12.2026`, `2026-02-31` | `NaiveDate` |
| `time` | `09:30:00`, `09:30:00.5` | `09:30`, `09:30:00Z` | `NaiveTime` |
| `date_time` | `2026-12-23T09:30:00+03:00`, `..Z` | a text without the offset | `DateTime<Utc>`, `DateTime<FixedOffset>` |
| `duration` | `P2W`, `P1DT12H`, `PT30S` | `P1Y`, `P1M`, `PT0.5S` | |
| `decimal` | `-12.50`, up to 28 digits | `12,5`, `1e3`, `+1`, `007` | |
| `int64` | `9007199254740993` | `1.0`, a number outside 64 bits | |
| `uuid` | `67437565-9b2e-4065-a038-4494cfe4a47a` | a text without hyphens | |

- The server checks the format, and the error is `invalid_format` at the address
  of the text. An expression is checked by its result.
- A JSON number is refused where the format is `decimal` or `int64`: a browser
  has already rounded it by then.
- The input of the form follows the format. `hint` names another one. A hint
  without a format checks nothing.
- `format` also works inside `each(..)`, for the items of a `Vec<String>`.

A file says which types and sizes it takes:

```rust
#[derive(Schema, Deserialize)]
struct Application {
    #[property(validate(file(accept = ".pdf,image/*", max_size = 200_000)))]
    resume: File,
}
```

- `accept` is written as in an HTML file input, so a form can pass it on. The
  server checks it too: an extension against the name, a type against the stated
  or detected one, and the first bytes of common formats against both.
- Browsers do not agree on the type of rare files, a `.pem` for example. List the
  extension there, with or without the type.
- The server takes a link whatever its size, and refuses it only for a type that
  the link itself states.

Options that are known only at run time come from a source:

```rust
struct Channels;

impl OptionSource for Channels {
    type Access = ();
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
  fixed list of values is an enum with `EnumSelect`.
- A form that opens with a stored value asks for its label. The options come from
  the first page of `load`; a source with more pages implements `find_chosen`,
  which looks the values in `context.chosen` up.
- `depends_on` names fields of the same record. The source receives those values
  and no others, under their field names, also when the record is embedded in
  another one. A value that is missing or is an expression is left out.
- In a `Vec<T>` item, `depends_on` names fields of the same row.
- A secret can neither have options nor be depended on.
- The derive registers the source. A type with a schema built by hand registers
  it in `HasSchema::register_loaders`; admission of an action or resource fails
  when a source is missing or two of them share a `KEY`.
- A source works in action inputs and resource configurations. The admission of a
  credential, whose form is filled in before there is anything to load with, and
  of topology settings refuses it.

A list that belongs to an account, such as the channels it can see, needs the
credential that the form has chosen. The source names its type as `Access`:

```rust
impl OptionSource for Channels {
    type Access = WithCredential<BearerTokenCredential>;
    const KEY: &'static str = "chat.channels";

    async fn load(
        context: LoaderContext<Self::Access>,
    ) -> Result<LoaderResult<SelectOption>, ValidationError> {
        list_channels(context.access.token(), context.filter, context.cursor).await
    }
}
```

- `WithCredential` comes from `nebula-credential` and the SDK prelude, and reads
  as what the credential opens to. `type Access = ()` is a source that needs none.
- The action or the resource needs exactly one `#[credential]` slot of that type.
  Admission fails without one, and with two, because the form could not tell which
  is meant. The credential of a resource that an action uses is not available.
- A credential that has a list of hosts it may be sent to is refused: a source sees
  the values of the form and does not say where it sends the secret.
- Whoever may edit the workflow or the resource sees the list. They can run the
  node with the same credential, so this shows nothing new. Return what a person
  needs to choose, and never the credential.
- When a source fails, the form learns only that it did.

A record whose fields are known only at run time, such as a row of the chosen
table, gets them from a source too:

```rust
struct Columns;

impl FieldSource for Columns {
    type Access = ();
    const KEY: &'static str = "shop.columns";

    async fn load(context: LoaderContext) -> Result<Vec<SourceField>, ValidationError> {
        let table = context.values.get("table").and_then(AuthoredValue::as_str);
        Ok(columns_of(table)
            .await?
            .map(|column| SourceField::new(column.title, Property::string))
            .collect())
    }
}

#[derive(Schema, Deserialize)]
struct Insert {
    table: String,
    #[property(fields(source = Columns, depends_on(table)))]
    row: serde_json::Map<String, Value>,
}
```

- It applies to a map with string keys and to `Option` of one. The rules for
  `depends_on`, registration and credentials are those of `options(..)`.
- A field has a name, which is the key in the map and may be any text, and any
  property without a secret, a source or a condition.
- The source describes the form and does not decide what is valid. The server
  checks that the value is an object and lets any of its values be an
  expression; the component checks the rest, because the table may have changed
  since the form was filled in. To forbid expressions, do it on the map itself:
  that covers every value in it.
- For a value of any shape, use `serde_json::Value`, which becomes `json`.

## Document

```json
{
  "version": 2,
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

`rules` lists what must hold between the fields, on the document for the fields of
the root and on a field for those below it:

```json
{
  "condition": {"op": "exactly_one", "paths": ["/file", "/url"]},
  "message": "Give a file or a link"
}
```

A field of `input.type` `mode` always submits `{"mode": "<key>", "value": payload}`.
While no variant is chosen, leave the key of the field out and show its
`placeholder`, such as "Keep as is". An optional one needs a way back to that.

A field of `input.type` `json` takes any JSON value, and `null` too unless it is
required. Offer a JSON editor, and leave the key out while the editor is empty.
Where its `expression` is `allowed`, an expression may also stand at any place
inside the value.

A field of `input.type` `use` takes a saved component, such as a connection or a
login:

```json
{"type": "use", "takes": {"kind": "component", "key": "postgres.database"}}
{"type": "use", "takes": {"kind": "ability", "key": "http.sign", "version": 1}}
```

- Offer the saved components that fit, and a way to add one. `component` takes one
  type; `ability` takes every type that offers it.
- The choice is no part of the submitted value. It goes beside the data as an
  entry of `sources`, and the data has `null` in that place:

  ```json
  {
    "data": {"db": null, "text": "select 1"},
    "sources": [{"kind": "use", "path": "/db", "id": "main", "of": "postgres.database"}]
  }
  ```

  `of` is the type of the chosen component. An id typed into `data` is refused with
  `use.value_given`.
- Its `expression` is always `forbidden`. An expression for the whole group around
  the field leaves the field without a component.
- A condition can ask only whether a component is chosen, with `set` and `empty`.

No node of a workflow can choose a component this way yet: activation refuses it
with `use.unsupported`, and the node binds a slot instead.

A field of `input.type` `list` with `widget` `key_value` holds items of exactly
two fields. Show a table of two columns, the key and the value.
`constraints.max_bytes` counts bytes of UTF-8; the other text limits count
characters. `constraints.unique_by` is a JSON Pointer inside an item to a value that no two
items may share.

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
- When the form opens with stored values, send them as `chosen`, at most 100 in
  one request, and get their options instead of a page:
  `{"field": "/channel", "values": {"workspace": "acme"}, "chosen": ["C1"]}`.
  `filter` and `cursor` do not apply then.
- Show a value that is not among the options as it is. It is valid.
- `source.credential`, when present, is the type of the credential that the
  options are listed with. See [below](#loading-with-a-credential).
- On `429` and `502` offer to try again. The user can still type a value:
  `allow_custom` is always true for a field with a source.
- `value_type` is the JSON type of such a value: send `42`, not `"42"`, when it
  is `integer`. It is absent when the declaration names no type. A listed option
  is valid whatever its type: send its value as it is.

## Loading fields

A field of `input.type` `dynamic` is an object whose fields the server describes
on request:

```json
{"type": "dynamic", "source": {"loader": "shop.columns", "depends_on": ["/table"]}}
```

`POST /orgs/{org}/workspaces/{ws}/actions/{key}/fields` loads them for an action
and `.../resource-types/{key}/fields` for a resource configuration:

```json
{"field": "/row", "values": {"table": "orders"}}
```

```json
{"fields": [{"key": "Order no.", "label": "Order no.", "required": "always",
             "expression": "allowed", "input": {"type": "number", "integer": true}}]}
```

- `field` and `values` are those of a request for options. Ask when the form
  shows the field and again when a value at `depends_on` changes.
- Each entry is a field as this document describes it, with one difference: `key`
  may be any text. Escape it as RFC 6901 requires when you build a pointer.
- Keep a value whose key is not among the loaded fields, show it, and let the
  user remove it. The list may have changed, and dropping the value would lose
  what the user entered.
- Until the fields are loaded, on `429`, on `502`, and for a `dynamic` field
  without `source`, offer a JSON editor.

## Loading with a credential

A `source` with a `credential` lists what an account can see:

```json
{"type": "select", "options": [], "searchable": true, "allow_custom": true,
 "source": {"loader": "chat.channels", "credential": "bearer_token"}}
```

1. `GET /actions/{key}/credential-slots`, or `.../resource-types/{key}/...`, lists
   the slots. Exactly one has this type as its `credential_key`.
2. Until the user has chosen a credential for that slot, ask for it first.
3. Send the id of the chosen one with the request for options or fields, under the
   `name` of the slot. The other slots may be there too and are ignored.

   ```json
   {"field": "/channel", "credential_bindings": {"account": "cred_01J..."}}
   ```

4. Ask again when the user chooses another credential.

`400` with the pointer `/credential_bindings/{slot}` says that the slot has no
credential (`credential.required`), or one that is not in this workspace
(`credential.not_found`), is revoked (`credential.revoked`), has another type
(`credential.wrong_type`) or may only be sent to certain hosts
(`credential.limited`). `409` says that the account needs a new login or is
blocked. The credential itself never leaves the server.

## Editing a stored resource

`GET /orgs/{org}/workspaces/{ws}/resources/{res}/config` returns what a `PUT` of
the resource takes. Lay `config` over the form of its `kind`:

1. Show the stored value of each field. Leave a field without one empty: its
   `default` is for a new form, and here it would look like a stored setting.
2. Name the places in `withheld`, JSON Pointers into `config`. With the reason
   `secret` the kind has made the field a secret since, and the value belongs in
   a credential. With `undeclared` the kind has no field for the value any more.
   Saving drops both. An item left out of a list is `null` in its place: ask for
   it again.
3. Validate the filled form at once. The kind may have changed since the
   resource was saved, so a stored `config` can break a rule of the form.
4. Submit the whole `config` with `version` as `expected_version`, and send
   `credential_bindings`, `topology` and `resilience_override` back unchanged
   when the form does not edit them: a `PUT` replaces them all.

A credential of a resource is not a field of its form.
`GET /resource-types/{key}/credential-slots` lists the slots of the kind: offer
the stored credentials whose `credential_key` is the one of the slot, and submit
the choice in `credential_bindings` under the slot's `name`.

## Editing a stored credential

`GET /orgs/{org}/workspaces/{ws}/credentials/{cred}/data` returns the `data` the
credential was made from, without its secrets, to whoever may change it. Lay it
over the form of its `credential_key`:

1. Fill in the values as for a stored resource. If `data` is `null`, the server
   does not know them: start with an empty form and say so.
2. `withheld` names the places of the secrets that were given, as JSON Pointers
   into `data`. A saved secret cannot be shown or kept: ask for it again, also
   where it is optional, or saving drops it.
3. Submit the whole `data` with `version` in a `PUT` of the credential, or in
   `POST .../reauthorize` if the type has a login. Both replace all of it.

To change only the name, the description or the tags, leave `data` out of the
`PUT`: the credential then stays as it is.

## Client rules

1. Keep the order of `fields` and `variants`.
2. `default` is a value to prefill *and submit*; the server does not fill it in.
3. The paths of conditions and of `depends_on` are JSON Pointers over the
   submitted value. A segment `*` is the list row that holds the field: for the
   field at `/to/1/address` the path `/to/*/kind` reads `/to/1/kind`. No key of
   a form is `*`, so it has no other meaning. A missing value
   satisfies only `ne` and `empty`. If a referenced value is an expression, its
   result is unknown, so show the field. `set` and `empty` may refer to a
   `secret` input, and the server answers them by whether one was submitted.
   `at_least_one`, `exactly_one` and `at_most_one` count the `paths` for which
   `set` holds. `before` and `ordered` compare the values of those `paths`, each
   with the next one: numbers by size, texts as their `constraints.format` says.
4. `required` holds whether or not the field is shown. Submit a hidden field
   only while it is required, with the value already entered or its `default`.
   If it has neither, name the missing field: the server will refuse the form.
5. The server refuses a form in which a condition of `rules` does not hold. Test
   them over what you are about to submit, those of a field only when it has a
   value, and in a list for every row. Show the `message` at the
   record, or a text of your own for the `op` when there is none. A
   condition whose result is unknown breaks no rule: leave it to the server.
   `server_rules: true`, on the document or on a field, means the server also
   checks something the document does not describe. A locally valid form can
   be rejected, so show the server's field errors.
6. `constraints.format` is a server check, not a hint. `url` is narrower than
   URL syntax: it takes `http://` or `https://` and needs a dot in the host, so
   `http://localhost` is refused. `email` takes `name@host`. The other names are
   [text formats](#dates-times-and-exact-numbers), and the value is always a
   string. HTML inputs write some of them shorter: add `:00` to the value of
   `time` and `datetime-local` when it has no seconds, and the offset to the
   latter. Treat a name you do not know as plain text and leave the check to the
   server.
7. Offer an expression editor only where `expression` is `allowed` or
   `required`. The API serves credential and resource forms through
   `FormSchema::literal_only()`: both store literal data, so an expression typed
   there would be kept as text.
8. Mask `secret` inputs. The document never contains a default or accepted
   values for a field that is a secret or contains one. One with
   `widget: "multiline"`, such as a private key, needs an input that keeps line
   breaks, the last one too: a password input drops them, and the key with them.
9. Fall back to a JSON editor for an unknown `input.type` or `root.kind`, and
   treat a condition with an unknown `op` like one whose result is unknown.

## Showing the server's errors

`POST .../workflows/{wf}/validate` checks a stored workflow without activating
it, and activation refuses a workflow with the same list `errors`:

```json
{
  "valid": false,
  "errors": [{
    "path": "/nodes/send/parameters/to/0/address",
    "rule": "min_length",
    "detail": "Must be at least 3 characters",
    "code": "PLUGIN_PLAN_GRAPH_V1:INVALID_PARAMETER_CONTRACT"
  }]
}
```

- What follows `/nodes/{key}/parameters` or `/trigger_bindings/{key}/config` is
  the place in the submitted value. With nothing after it, the error is about
  the whole form.
- `rule` is the code of the rule that the value broke. Show `detail` next to the
  field, or a text of your own for a `rule` you know.
- `/nodes/{key}/slot_bindings/{slot}` is a slot of the node, and `expected` the
  type of the resource or the credential it takes. `rule` is `required` (nothing
  is chosen), `not_found` (what is chosen does not exist in the workspace),
  `ambiguous` (nothing is chosen, and several have the name of the slot) or
  `incompatible` (what is chosen has another type). A start that is refused for
  its slots has the same entries.
- An entry without `rule` is about the workflow, such as a connection to a node
  that does not exist.
- A field with an expression, a template or a reference has no value yet. Its
  value is checked when the node runs.

A draft is saved with all of these mistakes but one. Creating or changing a
workflow answers `422` with such entries, and saves nothing, when a `secret` field
of a node or a trigger holds a text (`secret.plain_text`). A secret comes from a
credential.

A refused credential or resource names its fields by a `pointer` into the
request, `/data/api_key` or `/config/retry/delay_ms`. The rule is then the
`code`. `detail` never quotes what was submitted, so it has no numbers either:
the `constraints` of the field have them, and `rules` have the texts of their
author. `/data` or `/config` alone is the form as a whole.

## Compatibility

`version` is `FORM_SCHEMA_VERSION`. Adding an optional member or a new
`input.type`, `op` or constraint keeps the version, because of rule 9. Removing
or reinterpreting anything raises it. Version 2 added the segment `*`, which a
client of version 1 would take for a key without a value.

`form()` returns `FormExportError` for historical policy, an unknown property
kind, and a condition or dependency with no address in the submitted value, for
example a test of which externally tagged variant was chosen.
