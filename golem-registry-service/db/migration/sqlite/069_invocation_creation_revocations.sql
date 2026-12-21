-- The tombstone of the creation card of one invocation. The creation record lives with the
-- invocation, in its acceptance entry, and the registry keeps only the tombstone. Keyed as
-- initial_card_revocations.
CREATE TABLE invocation_creation_revocations
(
    card_key   BYTEA     NOT NULL,
    card_id    TEXT      NOT NULL,
    revoked_at TIMESTAMP NOT NULL,

    CONSTRAINT invocation_creation_revocations_pk
        PRIMARY KEY (card_key)
);
