-- The card store of the 2.0 card model. Every read is by card ID or by holder pair: no index
-- serves a read across holders or over descendants, and no row belongs to an agent's wallet.

-- One record per stored card, written once. The record holds the card's full ancestor list, so a
-- revocation check reads the tombstones of the card and its ancestors by ID. A revocation sets
-- revoked_at and deletes nothing; the record outlives its last installation.
CREATE TABLE stored_cards
(
    card_id    UUID      NOT NULL,
    data       BYTEA     NOT NULL,
    created_at TIMESTAMP NOT NULL,
    revoked_at TIMESTAMP,

    CONSTRAINT stored_cards_pk
        PRIMARY KEY (card_id)
);

-- One row per installation of a stored card in the wallet of a person, an account or a tool.
-- There is no index on card_id, so nothing lists the wallets that hold a card. A holder pair has
-- no size limit, so the key holds holder_key, the SHA-256 of the pair's canonical text, and
-- every read also compares the issuer and the subject.
CREATE TABLE wallet_entries
(
    holder_key     BYTEA NOT NULL,
    holder_issuer  TEXT  NOT NULL,
    holder_subject TEXT  NOT NULL,
    card_id        UUID  NOT NULL,

    CONSTRAINT wallet_entries_pk
        PRIMARY KEY (holder_key, card_id),
    CONSTRAINT wallet_entries_card_fk
        FOREIGN KEY (card_id) REFERENCES stored_cards (card_id)
);

-- The tombstone of one holder's initial card. An initial card is not stored; its card ID names
-- the holder pair and the agent type or tool that declares it. The key is card_key, the SHA-256
-- of the card ID text, and every read also compares card_id.
CREATE TABLE initial_card_revocations
(
    card_key   BYTEA     NOT NULL,
    card_id    TEXT      NOT NULL,
    revoked_at TIMESTAMP NOT NULL,

    CONSTRAINT initial_card_revocations_pk
        PRIMARY KEY (card_key)
);

-- The tombstone of one narrowing that an agent's oplog records. A narrowing is not stored; this
-- row is written only when the narrowing itself is revoked. Keyed as initial_card_revocations.
CREATE TABLE narrowing_revocations
(
    card_key   BYTEA     NOT NULL,
    card_id    TEXT      NOT NULL,
    revoked_at TIMESTAMP NOT NULL,

    CONSTRAINT narrowing_revocations_pk
        PRIMARY KEY (card_key)
);
