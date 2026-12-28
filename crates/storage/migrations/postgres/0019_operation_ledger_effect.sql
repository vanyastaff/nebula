-- What the effect of a slot does and where: the operation, its interface
-- version, and the resource with its credential ids and the fingerprint of its
-- configuration. All three are NULL for a slot whose owner described nothing,
-- which is every slot prepared before this migration.
--
-- `open_request` is the encrypted request of an effect without a known answer.
-- The write that records the answer erases it, and the check refuses a closed
-- slot that still holds one. The database never sees a plaintext request.
ALTER TABLE operation_ledger
    ADD COLUMN effect_operation TEXT,
    ADD COLUMN effect_version   BIGINT,
    ADD COLUMN effect_place     JSONB,
    ADD COLUMN open_request     BYTEA,
    ADD CONSTRAINT ck_operation_ledger__effect_operation
        CHECK (octet_length(effect_operation) BETWEEN 1 AND 64),
    ADD CONSTRAINT ck_operation_ledger__effect_version
        CHECK (effect_version BETWEEN 1 AND 4294967295),
    ADD CONSTRAINT ck_operation_ledger__effect_shape CHECK (
        (effect_operation IS NULL) = (effect_version IS NULL)
        AND (effect_operation IS NULL) = (effect_place IS NULL)
    ),
    ADD CONSTRAINT ck_operation_ledger__open_request CHECK (
        open_request IS NULL
        OR (effect_operation IS NOT NULL
            AND state IN ('prepared', 'outcome_unknown')
            AND octet_length(open_request) BETWEEN 1 AND 131072)
    );
