//! Object-safe view of a credential type, for plugins and the registry.

use std::any::Any;

use super::Capabilities;
use crate::CredentialDefinition;
use crate::service::ops::DeclaresCredentialOperations;

pub(crate) mod sealed {
    use crate::service::ops::{DeclaresCredentialOperations, ErasedOperations};

    pub trait Sealed {
        /// The operations the type declares, for [`CredentialRegistry`].
        ///
        /// [`CredentialRegistry`]: crate::CredentialRegistry
        fn erased_operations(&self) -> ErasedOperations;
    }

    impl<C: DeclaresCredentialOperations + 'static> Sealed for C {
        fn erased_operations(&self) -> ErasedOperations {
            C::operations().erase()
        }
    }
}

/// A credential type without its static type.
///
/// A plugin contributes its credential types as `Arc<dyn AnyCredential>`, and
/// [`CredentialRegistry::register`](crate::CredentialRegistry::register) takes
/// from one everything it needs to list the type and to run it.
///
/// Every type written with `#[credential]` implements this trait. It is sealed:
/// an integration cannot claim a key, a definition or a capability its type
/// does not have.
pub trait AnyCredential: sealed::Sealed + Any + Send + Sync + 'static {
    /// The typed key of this credential type, [`key_of::<C>()`](crate::key_of).
    fn key(&self) -> nebula_core::CredentialKey;
    /// The admitted integration-catalog definition of this credential type.
    fn definition(&self) -> Result<CredentialDefinition, crate::CredentialAdmissionError>;
    /// The capabilities whose operations this type declares.
    fn capabilities(&self) -> Capabilities;
    /// `self` as `Any`, to ask which type it is.
    ///
    /// Implementations must return `self`, not another `Any` value.
    fn as_any(&self) -> &dyn Any;
}

impl<C: DeclaresCredentialOperations + 'static> AnyCredential for C {
    fn key(&self) -> nebula_core::CredentialKey {
        crate::key_of::<C>()
    }

    fn definition(&self) -> Result<CredentialDefinition, crate::CredentialAdmissionError> {
        CredentialDefinition::admit_for::<C>()
    }

    fn capabilities(&self) -> Capabilities {
        C::operations().erase().capabilities()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
