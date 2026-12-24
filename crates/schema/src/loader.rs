//! Runtime loader registry and async loader types.
//!
//! All fallible paths now return [`ValidationError`] (unified error type).
//! Codes emitted:
//!
//! | Code | When |
//! |------|------|
//! | `loader.not_registered` | Named loader key not found in registry |
//! | `loader.duplicate_key` | Two different sources of one kind use one key |
//! | `loader.failed` | Loader invocation returned an error |
//! | `loader.result_too_large` | A loader page exceeded an item resource limit |
//! | `recursion_limit` | A context exceeded the value depth limit before dispatch |
//! | `schema.depth_limit` | Raw declarations exceeded the schema depth limit |
//! | `schema.unsupported_property_kind` | A declaration has an unknown secret policy |
//!
//! Lint-time warnings (`missing_loader`, `loader_without_dynamic`) are emitted
//! by the lint pass in `lint/mod.rs`, not here.
//!
//! # Resource bounds (what this layer does and does NOT enforce)
//!
//! The registry bounds page length, cumulative serialized bytes, returned
//! item depth, and value snapshot depth before dispatch. It does
//! **not** apply a **timeout**, **rate limit**, or **cache**: those need a
//! runtime, a clock, and a tenant identity that this crate deliberately has none
//! of (mirroring its `validator` / `expression` peers). The caller wiring a
//! loader (e.g. the engine) MUST wrap each call in its runtime's timeout (a hung
//! loader otherwise blocks validation indefinitely) and rate-limit per tenant /
//! loader key. If it caches, the cache key MUST capture **everything the loader's
//! output depends on** — the loader key, the **tenant**, and the `LoaderContext`
//! inputs the loader reads (`values`, `filter`, `cursor`, `metadata`). A loader
//! whose result depends on runtime `values` (e.g. a team-scoped option list) must
//! never share a cache entry across tenants or differing contexts; a partial key
//! such as `(loader_key, filter, cursor)` alone would leak one context's page to
//! another.

use std::{
    any::{Any, TypeId},
    collections::{BTreeSet, HashMap},
    future::Future,
    io::Write,
    pin::Pin,
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    AuthoredValue, FieldKey, SelectOption, ValuePath, error::ValidationError, field::Property,
    field_key, field_tree::push_children, path::FieldPath as SchemaPath,
};

/// Boxed future used by async loader functions.
pub type LoaderFuture<T> =
    Pin<Box<dyn Future<Output = Result<LoaderResult<T>, ValidationError>> + Send>>;

/// What a source works with besides the values of the form.
///
/// It is the `Access` of an [`OptionSource`] or a [`FieldSource`]: `()` for a
/// source that needs nothing else, or the credential of an account whose data the
/// source lists. The type of the latter lives with the credentials, which this
/// crate does not know.
pub trait SourceAccess: Sized + Send + 'static {
    /// Key of the credential type that has to be chosen before the source can
    /// load anything.
    const CREDENTIAL: Option<&'static str> = None;

    /// Take the access out of what the host granted, or `None` when the host
    /// granted something else.
    fn from_grant(grant: SourceGrant) -> Option<Self>;
}

impl SourceAccess for () {
    fn from_grant(_: SourceGrant) -> Option<Self> {
        Some(())
    }
}

/// What the host of a form opened for one request of a source, without its type.
///
/// Neither the form nor the schema can look inside.
#[derive(Default)]
pub struct SourceGrant(Option<Box<dyn Any + Send>>);

impl SourceGrant {
    /// Grant `access`, which [`SourceAccess::from_grant`] takes out by its type.
    #[must_use]
    pub fn new<T: Any + Send>(access: T) -> Self {
        Self(Some(Box::new(access)))
    }

    /// The granted value, if it is a `T`.
    #[must_use]
    pub fn take<T: Any>(self) -> Option<T> {
        self.0?.downcast().ok().map(|access| *access)
    }
}

impl std::fmt::Debug for SourceGrant {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SourceGrant")
            .finish_non_exhaustive()
    }
}

/// Request context before or after schema-bound redaction.
///
/// A raw context may contain unvalidated authored input. Schema entrypoints
/// apply `redacted` before dispatch; loaders receive data-only snapshots.
#[derive(Clone)]
pub struct LoaderContext<A = ()> {
    /// Key or schema path of the field currently requesting dynamic data.
    pub field_key: String,
    /// Input values, or the data-only snapshot after schema-bound redaction.
    ///
    /// For a field of a form
    /// ([`ValidSchema::load_field_options`](crate::ValidSchema::load_field_options))
    /// it holds the values the field depends on, keyed by field name.
    pub values: AuthoredValue,
    /// Optional free-text query from searchable UI controls.
    pub filter: Option<String>,
    /// Optional pagination cursor from previous response.
    pub cursor: Option<String>,
    /// Values whose options [`OptionSource::find_chosen`] looks up; empty in a
    /// request for a page.
    pub chosen: Vec<Value>,
    /// Loader-specific metadata.
    pub metadata: Option<Value>,
    /// What the source declared as its `Access`, such as a credential.
    pub access: A,
}

impl<A> std::fmt::Debug for LoaderContext<A> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoaderContext")
            .finish_non_exhaustive()
    }
}

impl LoaderContext {
    /// Construct a raw request for a specific field key.
    pub fn new(field_key: impl Into<String>, values: AuthoredValue) -> Self {
        Self {
            field_key: field_key.into(),
            values,
            filter: None,
            cursor: None,
            chosen: Vec::new(),
            metadata: None,
            access: (),
        }
    }

    /// Produces an inspectable schema-bound snapshot without making it
    /// executable. Loader dispatch remains available only through
    /// [`Schema`](struct@crate::Schema) and [`ValidSchema`](struct@crate::ValidSchema)
    /// entrypoints.
    ///
    /// # Errors
    ///
    /// Returns `recursion_limit` before copying input deeper than the value limit.
    /// Returns `schema.unsupported_property_kind` for unknown declarations;
    /// their secret policy cannot be inferred safely.
    pub fn with_secrets_redacted(
        self,
        schema: &crate::validated::ValidSchema,
    ) -> Result<RedactedLoaderContext, ValidationError> {
        self.redacted(schema.properties())
    }

    /// Schema and ValidSchema both bind loader input through this boundary.
    #[tracing::instrument(level = "debug", skip_all, fields(field_count = fields.len()))]
    pub(crate) fn redacted(
        mut self,
        fields: &[Property],
    ) -> Result<RedactedLoaderContext, ValidationError> {
        let snapshot = crate::context::redacted_loader_json(fields, &self.values)?;
        self.values = AuthoredValue::from_data(snapshot)?;
        Ok(self.projected(SourceGrant::default()))
    }

    /// Marks a context whose values were already projected without secrets and
    /// expressions.
    pub(crate) fn projected(self, grant: SourceGrant) -> RedactedLoaderContext {
        RedactedLoaderContext(self.with_access(grant))
    }

    /// Attach text filter.
    #[must_use]
    pub fn with_filter(mut self, filter: impl Into<String>) -> Self {
        self.filter = Some(filter.into());
        self
    }

    /// Attach pagination cursor.
    #[must_use]
    pub fn with_cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// Attach arbitrary metadata payload.
    #[must_use]
    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }
}

impl<A> LoaderContext<A> {
    fn with_access<B>(self, access: B) -> LoaderContext<B> {
        LoaderContext {
            field_key: self.field_key,
            values: self.values,
            filter: self.filter,
            cursor: self.cursor,
            chosen: self.chosen,
            metadata: self.metadata,
            access,
        }
    }
}

/// Proof that a loader request was scrubbed against its owning schema.
///
/// Construction is crate-private so executable loader paths cannot accept an
/// unbound [`LoaderContext`].
pub struct RedactedLoaderContext(LoaderContext<SourceGrant>);

impl RedactedLoaderContext {
    /// Returns the data-only, schema-scrubbed value snapshot.
    #[must_use]
    pub fn values(&self) -> &AuthoredValue {
        &self.0.values
    }
}

impl std::fmt::Debug for RedactedLoaderContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RedactedLoaderContext")
            .finish_non_exhaustive()
    }
}

/// Where a select field gets options that are known only at run time.
///
/// A field names its source as
/// `#[property(options(source = Channels, depends_on(workspace)))]`, and the
/// derive registers it with the type, so a field cannot name a source that
/// nobody provides.
///
/// ```
/// use nebula_schema::{
///     AuthoredValue, HasSchema, LoaderContext, LoaderRegistry, LoaderResult, OptionSource,
///     Schema, SelectOption, ValidationError,
/// };
///
/// struct Channels;
///
/// impl OptionSource for Channels {
///     type Access = ();
///     const KEY: &'static str = "chat.channels";
///
///     async fn load(context: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
///         let workspace = context.values.get("workspace").and_then(AuthoredValue::as_str);
///         Ok(match workspace {
///             Some("acme") => vec![SelectOption::new("C1", "general")].into(),
///             _ => vec![].into(),
///         })
///     }
/// }
///
/// #[derive(Schema)]
/// struct Message {
///     workspace: String,
///     #[property(options(source = Channels, depends_on(workspace)))]
///     channel: String,
/// }
///
/// let mut loaders = LoaderRegistry::new();
/// Message::register_loaders(&mut loaders);
/// Message::schema()?.check_loaders(&loaders)?;
/// # Ok::<(), nebula_schema::ValidationReport>(())
/// ```
pub trait OptionSource: 'static {
    /// What the source works with besides the values of the form; `()` for
    /// nothing.
    type Access: SourceAccess;

    /// Key that names the source in the schema; unique within one input type.
    const KEY: &'static str;

    /// Whether [`LoaderContext::filter`] narrows the result, so that the form
    /// offers a search box.
    const SEARCHABLE: bool = false;

    /// Load one page of options.
    ///
    /// The form learns only that loading failed and the log only the code of the
    /// error, because its text could quote what a provider answered.
    fn load(
        context: LoaderContext<Self::Access>,
    ) -> impl Future<Output = Result<LoaderResult<SelectOption>, ValidationError>> + Send;

    /// Find the options of the values in [`LoaderContext::chosen`], so that a form
    /// that opens with stored values can show their labels.
    ///
    /// The form gets only the options with one of these values and shows a value
    /// that has none as it is. By default they are looked for in the first page of
    /// [`load`](Self::load), so a source with more pages looks them up by value
    /// here.
    fn find_chosen(
        context: LoaderContext<Self::Access>,
    ) -> impl Future<Output = Result<LoaderResult<SelectOption>, ValidationError>> + Send {
        Self::load(context)
    }
}

/// Where a dynamic field gets the fields of its record, which are known only at
/// run time: the columns of the chosen table, the parameters of the chosen model.
///
/// ```
/// use nebula_schema::{
///     AuthoredValue, FieldSource, LoaderContext, Property, Schema, SourceField, ValidationError,
///     field_key,
/// };
/// use serde_json::{Map, Value};
///
/// struct Columns;
///
/// impl FieldSource for Columns {
///     type Access = ();
///     const KEY: &'static str = "shop.columns";
///
///     async fn load(context: LoaderContext) -> Result<Vec<SourceField>, ValidationError> {
///         let table = context.values.get("table").and_then(AuthoredValue::as_str);
///         Ok(match table {
///             Some("orders") => vec![
///                 SourceField::new("Order no.", |key| Property::integer(key).required()),
///                 SourceField::new("Comment", Property::string),
///             ],
///             _ => vec![],
///         })
///     }
/// }
///
/// #[derive(Schema)]
/// struct Insert {
///     table: String,
///     #[property(fields(source = Columns, depends_on(table)))]
///     row: Map<String, Value>,
/// }
/// ```
///
/// The schema checks only that the submitted value is an object. Which keys it
/// may have is the source's answer of one moment, so the owner checks them when
/// it uses the value.
pub trait FieldSource: 'static {
    /// As [`OptionSource::Access`].
    type Access: SourceAccess;

    /// Key that names the source in the schema; unique within one input type.
    const KEY: &'static str;

    /// Load the fields of the record.
    ///
    /// Errors are reported as those of [`OptionSource::load`].
    fn load(
        context: LoaderContext<Self::Access>,
    ) -> impl Future<Output = Result<Vec<SourceField>, ValidationError>> + Send;
}

/// One field of a dynamic record, as a [`FieldSource`] describes it.
///
/// It stands alone: it may not hold a secret, have a source of its own or depend
/// on another field.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct SourceField {
    /// The key to submit the value under. Any text, for example a column title.
    pub name: String,
    /// How the value is entered. Its key is a stand-in, and its label defaults to
    /// `name`.
    ///
    /// It describes the form only. Nothing in it restricts the submitted value,
    /// `no_expression` included: declare that on the dynamic field, which then
    /// forbids expressions in the whole record.
    pub property: Property,
}

impl SourceField {
    /// Describe the field that is submitted as `name`.
    ///
    /// A name may be any text and a [`FieldKey`] may not, so `property` receives a
    /// stand-in for the key: `SourceField::new("Order no.", Property::integer)`.
    pub fn new<P: Into<Property>>(
        name: impl Into<String>,
        property: impl FnOnce(FieldKey) -> P,
    ) -> Self {
        Self {
            name: name.into(),
            property: property(field_key!("field")).into(),
        }
    }
}

/// Generic async loader wrapper.
pub struct Loader<T: Send + 'static>(
    Arc<dyn Fn(LoaderContext<SourceGrant>) -> LoaderFuture<T> + Send + Sync + 'static>,
);

impl<T: Send + 'static> Loader<T> {
    /// Wrap an async closure into a reusable loader object.
    pub fn new<F, Fut>(loader: F) -> Self
    where
        F: Fn(LoaderContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<LoaderResult<T>, ValidationError>> + Send + 'static,
    {
        Self::with_access(loader)
    }

    /// As [`Self::new`], for a loader that needs the access `A`.
    fn with_access<A, F, Fut>(loader: F) -> Self
    where
        A: SourceAccess,
        F: Fn(LoaderContext<A>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<LoaderResult<T>, ValidationError>> + Send + 'static,
    {
        Self(Arc::new(move |mut context| {
            match A::from_grant(std::mem::take(&mut context.access)) {
                Some(access) => Box::pin(loader(context.with_access(access))),
                None => Box::pin(std::future::ready(Err(ValidationError::builder(
                    "loader.no_access",
                )
                .message("the host did not grant what the source needs")
                .build()))),
            }
        }))
    }

    /// Executes a schema-scrubbed request.
    pub(crate) async fn call(
        &self,
        context: RedactedLoaderContext,
    ) -> Result<LoaderResult<T>, ValidationError> {
        (self.0)(context.0).await
    }
}

impl<T: Send + 'static> Clone for Loader<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

// Loader closures have no meaningful value equality.

impl<T: Send + 'static> std::fmt::Debug for Loader<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Loader(<async fn>)")
    }
}

/// Paginated result returned from runtime loaders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoaderResult<T> {
    /// Page of resolved items.
    pub items: Vec<T>,
    /// Cursor for fetching next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Optional total item count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

impl<T> LoaderResult<T> {
    /// Build a non-paginated result.
    #[must_use]
    pub const fn done(items: Vec<T>) -> Self {
        Self {
            items,
            next_cursor: None,
            total: None,
        }
    }

    /// Build a paginated result with next cursor.
    pub fn page(items: Vec<T>, cursor: impl Into<String>) -> Self {
        Self {
            items,
            next_cursor: Some(cursor.into()),
            total: None,
        }
    }

    /// Attach total count.
    #[must_use]
    pub const fn with_total(mut self, total: u64) -> Self {
        self.total = Some(total);
        self
    }
}

impl<T> From<Vec<T>> for LoaderResult<T> {
    fn from(items: Vec<T>) -> Self {
        Self::done(items)
    }
}

/// Loader returning select options.
pub type OptionLoader = Loader<SelectOption>;
/// Loader returning the fields of a dynamic record.
pub type RecordLoader = Loader<SourceField>;

/// Build a runtime data path from a loader request's pointer or schema path.
///
/// Falls back to root if the string is not a valid schema path.
fn field_path_from_key(key: &str) -> ValuePath {
    if key.starts_with('/') {
        ValuePath::parse(key).unwrap_or_else(ValuePath::root)
    } else {
        SchemaPath::parse(key).map_or_else(|_| ValuePath::root(), Into::into)
    }
}

/// Use the path from a loader-returned error if it's non-root, otherwise fall
/// back to the request field path.
fn field_path_from_err_or(fallback: &ValuePath, err: &ValidationError) -> ValuePath {
    if err.path().is_root() {
        fallback.clone()
    } else {
        err.path().clone()
    }
}

/// Hard ceiling on the number of items a single loader page may return.
///
/// A loader returning more than this fails `loader.result_too_large` instead of
/// flowing an unbounded result into validation, the UI, or serialization — a
/// misbehaving (or hostile) loader must paginate via [`LoaderResult::next_cursor`].
/// Item bytes and depth have separate ceilings below. Timeout, rate-limit, and
/// cache concerns belong to the caller's runtime (see [`LoaderRegistry`]).
pub const MAX_LOADER_ITEMS: usize = 10_000;
/// Maximum number of chosen values whose options one request looks up.
pub const MAX_CHOSEN_VALUES: usize = 100;

/// Hard ceiling on the serialized bytes of one loader page: its items and cursor.
pub const MAX_LOADER_PAGE_BYTES: usize = 1_048_576;

/// Hard ceiling on JSON nesting inside one loader item.
pub const MAX_LOADER_ITEM_DEPTH: u8 = crate::value::MAX_VALUE_DEPTH;

trait LoaderPageItem: Serialize + Send + 'static {
    /// What this kind of loader is called in messages.
    const KIND: &'static str;

    /// Nesting of the JSON the item carries.
    fn depth(&self) -> usize;
}

impl LoaderPageItem for SourceField {
    const KIND: &'static str = "record";

    /// The deepest value the declaration describes: a default or an option
    /// counts from the level of the field that holds it. The values of a rule
    /// are limited where it is built.
    fn depth(&self) -> usize {
        let mut deepest = 0;
        let mut level = vec![&self.property];
        for nesting in 0.. {
            let mut children = Vec::new();
            for property in level {
                let mut own = property.default().map_or(0, json_depth);
                if let Property::Select(select) = property {
                    let options = select.options.iter().map(LoaderPageItem::depth);
                    own = own.max(options.max().unwrap_or(0));
                }
                deepest = deepest.max(own.saturating_add(nesting));
                push_children(property, &mut children);
            }
            if children.is_empty() {
                break;
            }
            level = children;
        }
        deepest
    }
}

impl LoaderPageItem for SelectOption {
    const KIND: &'static str = "option";

    fn depth(&self) -> usize {
        json_depth(&self.value)
    }
}

fn enforce_page_bounds<T: LoaderPageItem>(
    result: LoaderResult<T>,
    key: &str,
    path: &ValuePath,
) -> Result<LoaderResult<T>, ValidationError> {
    let count = result.items.len();
    if count > MAX_LOADER_ITEMS {
        return Err(loader_page_limit_error(
            key,
            path,
            "item count",
            count,
            MAX_LOADER_ITEMS,
        ));
    }

    for item in &result.items {
        let item_depth = item.depth();
        if item_depth > usize::from(MAX_LOADER_ITEM_DEPTH) {
            return Err(loader_page_limit_error(
                key,
                path,
                "item depth",
                item_depth,
                usize::from(MAX_LOADER_ITEM_DEPTH),
            ));
        }
    }

    let mut byte_counter = LoaderPageByteCounter::new(MAX_LOADER_PAGE_BYTES);
    let encoded = result
        .items
        .iter()
        .try_for_each(|item| serde_json::to_writer(&mut byte_counter, item))
        .and_then(|()| serde_json::to_writer(&mut byte_counter, &result.next_cursor));
    match encoded {
        Ok(()) => Ok(result),
        Err(_) if byte_counter.exceeded => Err(loader_page_limit_error(
            key,
            path,
            "serialized page bytes",
            byte_counter.attempted_bytes,
            MAX_LOADER_PAGE_BYTES,
        )),
        Err(error) => Err(ValidationError::builder("loader.failed")
            .at(path.clone())
            .message("loader result encoding failed")
            .param("loader", Value::String(key.to_owned()))
            .private_source(error)
            .build()),
    }
}

fn json_depth(value: &Value) -> usize {
    let mut maximum_depth = 0;
    let mut pending = vec![(value, 0_usize)];
    while let Some((value, depth)) = pending.pop() {
        maximum_depth = maximum_depth.max(depth);
        match value {
            Value::Array(values) => {
                pending.extend(values.iter().map(|value| (value, depth.saturating_add(1))));
            },
            Value::Object(values) => {
                pending.extend(
                    values
                        .values()
                        .map(|value| (value, depth.saturating_add(1))),
                );
            },
            _ => {},
        }
    }
    maximum_depth
}

fn loader_page_limit_error(
    key: &str,
    path: &ValuePath,
    resource: &'static str,
    count: usize,
    limit: usize,
) -> ValidationError {
    tracing::warn!(
        target: "nebula_schema::loader",
        loader_key = %key,
        resource,
        count,
        limit,
        "loader page resource limit exceeded"
    );
    ValidationError::builder("loader.result_too_large")
        .at(path.clone())
        .message("loader page exceeds a resource limit")
        .param("loader", Value::String(key.to_owned()))
        .param("resource", resource)
        .param("count", usize_as_u64(count))
        .param("limit", usize_as_u64(limit))
        .build()
}

fn usize_as_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

struct LoaderPageByteCounter {
    written_bytes: usize,
    attempted_bytes: usize,
    limit_bytes: usize,
    exceeded: bool,
}

impl LoaderPageByteCounter {
    const fn new(limit_bytes: usize) -> Self {
        Self {
            written_bytes: 0,
            attempted_bytes: 0,
            limit_bytes,
            exceeded: false,
        }
    }
}

impl Write for LoaderPageByteCounter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.attempted_bytes = self.written_bytes.saturating_add(buffer.len());
        if self.attempted_bytes > self.limit_bytes {
            self.exceeded = true;
            return Err(std::io::Error::other("loader page byte limit exceeded"));
        }
        self.written_bytes = self.attempted_bytes;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The loaders of one kind and the sources they came from.
#[derive(Debug, Clone)]
struct LoaderTable<T: Send + 'static> {
    loaders: HashMap<String, Loader<T>>,
    sources: HashMap<&'static str, TypeId>,
    conflicts: BTreeSet<&'static str>,
}

impl<T: Send + 'static> Default for LoaderTable<T> {
    fn default() -> Self {
        Self {
            loaders: HashMap::new(),
            sources: HashMap::new(),
            conflicts: BTreeSet::new(),
        }
    }
}

impl<T: LoaderPageItem> LoaderTable<T> {
    fn add_source<S: 'static>(&mut self, key: &'static str, loader: Loader<T>) {
        let source = TypeId::of::<S>();
        match self.sources.get(key) {
            Some(known) if *known == source => {},
            None if !self.loaders.contains_key(key) => {
                self.sources.insert(key, source);
                self.loaders.insert(key.to_owned(), loader);
            },
            _ => {
                self.conflicts.insert(key);
            },
        }
    }

    async fn load(
        &self,
        key: &str,
        context: RedactedLoaderContext,
    ) -> Result<LoaderResult<T>, ValidationError> {
        let kind = T::KIND;
        let field_path = field_path_from_key(&context.0.field_key);
        let Some(loader) = self.loaders.get(key) else {
            tracing::warn!(
                target: "nebula_schema::loader",
                loader_key = %key,
                kind,
                "loader not registered"
            );
            return Err(ValidationError::builder("loader.not_registered")
                .at(field_path)
                .message(format!("{kind} loader `{key}` is not registered"))
                .param("loader", Value::String(key.to_owned()))
                .build());
        };
        let result = loader.call(context).await.map_err(|e| {
            tracing::warn!(
                target: "nebula_schema::loader",
                loader_key = %key,
                kind,
                code = %e.code(),
                "loader call failed"
            );
            ValidationError::builder("loader.failed")
                .at(field_path_from_err_or(&field_path, &e))
                .message(format!("{kind} loader failed"))
                .param("loader", Value::String(key.to_owned()))
                .private_source(e)
                .build()
        })?;
        enforce_page_bounds(result, key, &field_path)
    }
}

/// Runtime registry for named loader functions.
///
/// Options and fields are named separately, so both may use one key.
#[derive(Debug, Clone, Default)]
pub struct LoaderRegistry {
    options: LoaderTable<SelectOption>,
    records: LoaderTable<SourceField>,
}

impl LoaderRegistry {
    /// Create an empty loader registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register an [`OptionSource`] under its key.
    ///
    /// Registering the same source again is harmless, because several fields
    /// may use it. A different loader under the same key is kept out and
    /// reported by [`ValidSchema::check_loaders`](crate::ValidSchema::check_loaders).
    pub fn add_option_source<S: OptionSource>(&mut self) {
        let loader = OptionLoader::with_access(|context: LoaderContext<S::Access>| async move {
            if context.chosen.is_empty() {
                S::load(context).await
            } else {
                S::find_chosen(context).await
            }
        });
        self.options.add_source::<S>(S::KEY, loader);
    }

    /// Register a [`FieldSource`] under its key, by the rules of
    /// [`add_option_source`](Self::add_option_source).
    pub fn add_field_source<S: FieldSource>(&mut self) {
        let loader = RecordLoader::with_access(|context| async move {
            S::load(context).await.map(LoaderResult::done)
        });
        self.records.add_source::<S>(S::KEY, loader);
    }

    /// Keys that two different sources of one kind claim.
    pub(crate) fn conflicts(&self) -> impl Iterator<Item = &'static str> {
        self.options
            .conflicts
            .iter()
            .chain(&self.records.conflicts)
            .copied()
    }

    pub(crate) fn has_option_loader(&self, key: &str) -> bool {
        self.options.loaders.contains_key(key)
    }

    pub(crate) fn has_record_loader(&self, key: &str) -> bool {
        self.records.loaders.contains_key(key)
    }

    /// Register option loader using builder style.
    #[must_use]
    pub fn register_option<F, Fut>(mut self, key: impl Into<String>, loader: F) -> Self
    where
        F: Fn(LoaderContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<LoaderResult<SelectOption>, ValidationError>> + Send + 'static,
    {
        self.options
            .loaders
            .insert(key.into(), OptionLoader::new(loader));
        self
    }

    /// Register record loader using builder style.
    #[must_use]
    pub fn register_record<F, Fut>(mut self, key: impl Into<String>, loader: F) -> Self
    where
        F: Fn(LoaderContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<LoaderResult<SourceField>, ValidationError>> + Send + 'static,
    {
        self.records
            .loaders
            .insert(key.into(), RecordLoader::new(loader));
        self
    }

    /// Resolve and execute option loader by key.
    ///
    /// # Errors
    ///
    /// Returns `ValidationError` with code `loader.not_registered` when `key`
    /// is not registered, or `loader.failed` if the loader returns an error.
    /// Both errors carry the requesting field's path (from `context.field_key`).
    ///
    /// cancel-safe: the registry holds no mutable state; a cancelled call drops
    /// the in-flight loader future (see [`Loader::call`]).
    #[tracing::instrument(
        level = "info",
        target = "nebula_schema::loader",
        skip(self, context),
        fields(loader_key = %key, field_key = %context.0.field_key)
    )]
    pub(crate) async fn load_options(
        &self,
        key: &str,
        context: RedactedLoaderContext,
    ) -> Result<LoaderResult<SelectOption>, ValidationError> {
        self.options.load(key, context).await
    }

    /// Resolve and execute record loader by key.
    ///
    /// # Errors
    ///
    /// As [`Self::load_options`].
    ///
    /// cancel-safe: as [`Self::load_options`].
    #[tracing::instrument(
        level = "info",
        target = "nebula_schema::loader",
        skip(self, context),
        fields(loader_key = %key, field_key = %context.0.field_key)
    )]
    pub(crate) async fn load_records(
        &self,
        key: &str,
        context: RedactedLoaderContext,
    ) -> Result<LoaderResult<SourceField>, ValidationError> {
        self.records.load(key, context).await
    }
}

#[cfg(test)]
#[path = "loader_tests.rs"]
mod tests;
