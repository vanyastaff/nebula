//! What the backends share to find executions that another build left behind.

use chrono::{DateTime, Utc};
use nebula_storage_port::StorageError;

const PAGE_LIMITS: std::ops::RangeInclusive<u32> = 1..=256;

pub(crate) fn check_limit(limit: u32) -> Result<(), StorageError> {
    if PAGE_LIMITS.contains(&limit) {
        return Ok(());
    }
    Err(StorageError::InvalidInput(
        "left-behind page limit must be in 1..=256".into(),
    ))
}

/// The smallest id of a control message made at `instant` or later. The id is a
/// ULID, which begins with the milliseconds of its creation, and nothing else
/// says how long a message has been waiting.
pub(crate) fn first_message_id_at(instant: DateTime<Utc>) -> [u8; 16] {
    let millis = u64::try_from(instant.timestamp_millis()).unwrap_or(0);
    let mut id = [0; 16];
    id[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_lies_between_the_bounds_of_its_millisecond_and_a_later_one() {
        let before = Utc::now();
        let id = nebula_core::ExecutionId::new().as_bytes();
        let after = Utc::now() + chrono::Duration::milliseconds(1);
        assert!(id >= first_message_id_at(before));
        assert!(id < first_message_id_at(after));
    }
}
