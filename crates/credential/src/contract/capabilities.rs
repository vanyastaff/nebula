//! The capability set of a credential type.

use bitflags::bitflags;

bitflags! {
    /// What a credential type can do beyond acquiring and projecting material.
    ///
    /// A flag is set when the type declares the operation of that sub-trait, so
    /// no metadata field can claim one. Discovery reads the set through
    /// [`CredentialRegistry::capabilities_of`](crate::CredentialRegistry::capabilities_of)
    /// or [`CredentialRegistry::iter_compatible`](crate::CredentialRegistry::iter_compatible).
    #[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Hash)]
    pub struct Capabilities: u8 {
        /// Credential implements [`Interactive`](crate::Interactive).
        const INTERACTIVE = 1 << 0;
        /// Credential implements [`Refreshable`](crate::Refreshable).
        const REFRESHABLE = 1 << 1;
        /// Credential implements [`Revocable`](crate::Revocable).
        const REVOCABLE = 1 << 2;
        /// Credential implements [`Testable`](crate::Testable).
        const TESTABLE = 1 << 3;
        /// Credential implements [`Dynamic`](crate::Dynamic).
        const DYNAMIC = 1 << 4;
    }
}
