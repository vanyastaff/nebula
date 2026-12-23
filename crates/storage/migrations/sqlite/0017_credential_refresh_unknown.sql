-- The gate of a refresh whose outcome is unknown: the provider answered with a
-- server error or not at all, so nothing proves whether the refresh token was
-- used. `refresh_unknown_attempts` counts such attempts in a row and
-- `refresh_unknown_not_before` is when the next one may go out. The proven
-- refusals keep `refresh_retry_*`; a row never has both gates.
ALTER TABLE credentials ADD COLUMN refresh_unknown_attempts INTEGER
    CONSTRAINT ck_credentials__refresh_unknown_attempts CHECK (
        refresh_unknown_attempts IS NULL
        OR (typeof(refresh_unknown_attempts) = 'integer'
            AND refresh_unknown_attempts BETWEEN 1 AND 255
            AND record_state = 'live'
            AND refresh_retry_mode IS NULL)
    );
ALTER TABLE credentials ADD COLUMN refresh_unknown_not_before INTEGER
    CONSTRAINT ck_credentials__refresh_unknown_not_before CHECK (
        (refresh_unknown_not_before IS NULL) = (refresh_unknown_attempts IS NULL)
        AND (refresh_unknown_not_before IS NULL
            OR typeof(refresh_unknown_not_before) = 'integer')
    );
