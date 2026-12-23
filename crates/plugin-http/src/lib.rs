//! # nebula-plugin-http
//!
//! The first-party **`http`** plugin: any HTTP API as a resource, and the
//! action that sends a request to it. It lets a workflow call a service no
//! plugin was written for.
//!
//! - [`Api`] (`http.api`) is the resource: a base URL, the bounds of a request
//!   and at most one credential. Every run that uses the row shares its
//!   connection pool and its rate limit.
//! - [`SendRequest`] (`http.request`) is the action: method, path, query,
//!   headers and body in; status, headers and body out.
//!
//! The credential goes only to the base URL's origin: a request path cannot
//! leave it, redirects are answers and never followed, and a request cannot set
//! a credential header of its own.
//!
//! By default a row connects to public addresses only, so whoever may create a
//! resource cannot reach the network the worker runs in. The deployment lifts
//! that with [`HttpPlugin::connecting_to`].
//!
//! The credential types come from the `core` plugin, which this one depends on.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod answer;
mod api;
mod input;
mod plugin;
mod request;

pub use answer::{Answer, BodyFormat};
pub use api::{Api, ApiConfig};
pub use input::{Body, HttpMethod, Parameter, RequestInput};
pub use nebula_sdk::integration::resource::http::AddressPolicy;
pub use plugin::HttpPlugin;
pub use request::SendRequest;
