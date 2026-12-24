-- Why a worker reports a stored resource as failed: a closed reason, the
-- credential slot it is about, if any, and a text for a person. All three are
-- NULL for a snapshot in any other phase, and for one whose worker does not
-- report a reason. The text never holds config or credential material.
ALTER TABLE resource_status_snapshots ADD COLUMN failure_reason TEXT
    CONSTRAINT ck_resource_status_snapshots__failure_reason CHECK (
        failure_reason IN ('credential_missing', 'credential_login_required',
            'credential_busy', 'credential_unusable', 'settings_refused', 'temporary',
            'installation')
    );
ALTER TABLE resource_status_snapshots ADD COLUMN failure_slot TEXT
    CONSTRAINT ck_resource_status_snapshots__failure_slot CHECK (
        failure_slot IS NULL
        OR (failure_reason IS NOT NULL
            AND length(CAST(failure_slot AS BLOB)) BETWEEN 1 AND 128)
    );
ALTER TABLE resource_status_snapshots ADD COLUMN failure_message TEXT
    CONSTRAINT ck_resource_status_snapshots__failure_message CHECK (
        (failure_message IS NULL) = (failure_reason IS NULL)
        AND (failure_message IS NULL OR length(CAST(failure_message AS BLOB)) <= 1024)
    );
