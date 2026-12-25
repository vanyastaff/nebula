//! Shared first-party deployment assembly.
//!
//! Server and worker applications select the same linked plugin release and
//! runtime wiring here. Executable roots retain environment configuration,
//! database opening, signals and process lifetime. This unpublished application
//! package is not a supported SDK or downstream embedding interface.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod panic_hook;
mod private_network;
mod release;
pub mod worker;

pub use panic_hook::install_panic_hook;
pub use private_network::{
    AddressPolicy, HTTP_PRIVATE_NETWORK_ENV, InvalidPrivateNetwork, POSTGRES_PRIVATE_NETWORK_ENV,
    ResourceAddresses,
};
pub use release::{CoreRelease, CoreReleaseError};
