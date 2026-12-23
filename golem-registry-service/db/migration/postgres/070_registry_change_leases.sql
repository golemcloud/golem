-- The single state row of the registry change journal. Every event writer updates it in the
-- transaction that inserts the event, so a rollback restores the number and event numbers are
-- consecutive in commit order. removal_event_id is the number of the latest event that removes
-- authority. Retention cleanup deletes journal rows only, so both numbers outlive the events.
-- lease_duration_ms and clock_rate_margin_ms hold the lease policy. The first registry that
-- starts stores its policy, and a registry with another policy refuses to start.
CREATE TABLE registry_change_state
(
    state_id             INTEGER NOT NULL,
    committed_event_id   BIGINT  NOT NULL,
    removal_event_id     BIGINT  NOT NULL,
    lease_duration_ms    BIGINT,
    clock_rate_margin_ms BIGINT,

    CONSTRAINT registry_change_state_pk
        PRIMARY KEY (state_id),
    CONSTRAINT registry_change_state_single_row_check
        CHECK (state_id = 1)
);

INSERT INTO registry_change_state (state_id, committed_event_id, removal_event_id)
SELECT 1,
       CASE WHEN is_called THEN last_value ELSE 0 END,
       CASE WHEN is_called THEN last_value ELSE 0 END
FROM registry_change_events_event_id_seq;

ALTER TABLE registry_change_events
    ALTER COLUMN event_id DROP DEFAULT;

DROP SEQUENCE registry_change_events_event_id_seq;

ALTER TABLE registry_change_events
    ADD holder_issuer TEXT;

ALTER TABLE registry_change_events
    ADD holder_subject TEXT;

ALTER TABLE registry_change_events
    ADD card_id TEXT;

ALTER TABLE registry_change_events
    ADD token_id UUID;

ALTER TABLE registry_change_events
    ADD limit_target BYTEA;
