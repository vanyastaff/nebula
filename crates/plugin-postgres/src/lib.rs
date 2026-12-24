//! # nebula-plugin-postgres
//!
//! The first-party **`postgres`** plugin: a PostgreSQL database as a resource,
//! and the actions that read and change it.
//!
//! - [`Database`] (`postgres.database`) is the resource: where the server is,
//!   the bounds of a statement and the login. Every run that uses the row
//!   shares its connections.
//! - [`Query`] (`postgres.query`) runs one statement that only reads.
//! - [`Execute`] (`postgres.execute`) runs one statement that may change data,
//!   in a transaction of its own.
//!
//! A value never becomes a part of the SQL: the text of a statement is written
//! in the workflow and takes no expression, values are its parameters.
//!
//! By default a row connects to public addresses only, so whoever may create a
//! resource cannot reach the network the worker runs in. The deployment lifts
//! that with [`PostgresPlugin::connecting_to`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod actions;
mod codec;
mod config;
mod database;
mod plugin;
mod refusal;
mod session;

pub use actions::{Changed, Execute, Query, Rows, StatementInput};
pub use config::{DatabaseConfig, TlsMode};
pub use database::{Connection, Database};
pub use nebula_resource::AddressPolicy;
pub use plugin::PostgresPlugin;
pub use session::Transaction;
