//! The seam between an effect owner and the keys that protect the requests it
//! leaves in the operation ledger.

use core::fmt;

use crate::dto::{RequestAddress, SealedRequest, SecretBytes};

/// Seals the request of an effect that has no answer yet, and opens it again.
///
/// The owner of an effect seals its request before the ledger prepares the
/// slot, so no backend ever sees the plaintext. Opening needs the exact
/// [`RequestAddress`] the request was sealed for.
///
/// A vault decides nothing about *whether* a request may be kept — a request
/// that carries a secret must never reach it — and grants no authority to send
/// what it opens.
pub trait RequestVault: Send + Sync + fmt::Debug {
    /// Encrypt `request` for `address`.
    ///
    /// # Errors
    ///
    /// Returns [`RequestVaultError::KeyUnavailable`] when the key cannot be
    /// loaded now, and [`RequestVaultError::TooLong`] or
    /// [`RequestVaultError::SealFailed`] when this request cannot be sealed.
    /// Nothing was stored in any case.
    fn seal(
        &self,
        address: &RequestAddress<'_>,
        request: &[u8],
    ) -> Result<SealedRequest, RequestVaultError>;

    /// Decrypt a request sealed for `address`.
    ///
    /// # Errors
    ///
    /// Returns [`RequestVaultError::KeyUnavailable`] when the key it was
    /// sealed under is not loaded, and [`RequestVaultError::Rejected`] when
    /// the envelope is malformed, altered, or sealed for another address.
    fn open(
        &self,
        address: &RequestAddress<'_>,
        sealed: &SealedRequest,
    ) -> Result<SecretBytes, RequestVaultError>;
}

/// Closed failure of a [`RequestVault`]; never carries request, key or
/// envelope bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RequestVaultError {
    /// The key to seal or open with is not available. A later try may work.
    #[error("request encryption key is unavailable")]
    KeyUnavailable,
    /// The request does not fit a [`SealedRequest`].
    #[error("request is too long to seal")]
    TooLong,
    /// The request could not be encrypted.
    #[error("request could not be sealed")]
    SealFailed,
    /// The envelope is malformed, altered, or sealed for another address.
    #[error("sealed request was rejected")]
    Rejected,
}
