-- The tombstone of the creation card of one invocation. The registry keeps only the
-- tombstone, not the creation record. Keyed as initial_card_revocations.
CREATE TABLE invocation_creation_revocations
(
    card_key   BYTEA     NOT NULL,
    card_id    TEXT      NOT NULL,
    revoked_at TIMESTAMP NOT NULL,

    CONSTRAINT invocation_creation_revocations_pk
        PRIMARY KEY (card_key)
);
