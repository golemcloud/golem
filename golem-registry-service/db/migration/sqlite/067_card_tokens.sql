-- Card tokens of the 2.0 card model. A row holds the SHA-256 hash of the token value, never the
-- value. The card ID is the typed text form, because a token can present a card that has no
-- stored record. A card ID has no size limit, so the index holds card_key, the SHA-256 of the card
-- ID text, and every read also compares card_id. A revocation sets revoked_at and deletes nothing.
-- The registry holds no record of a lent child, so its token keeps the complete child card in
-- lent_child. No other token has a copy.
CREATE TABLE card_tokens
(
    token_id        UUID      NOT NULL,
    value_hash      BYTEA     NOT NULL,
    card_key        BYTEA     NOT NULL,
    card_id         TEXT      NOT NULL,
    maker_issuer    TEXT,
    maker_subject   TEXT,
    expires_at      TIMESTAMP,
    source_networks BYTEA     NOT NULL,
    session         TEXT,
    revoked_at      TIMESTAMP,
    lent_child      BYTEA,

    CONSTRAINT card_tokens_pk
        PRIMARY KEY (token_id),
    CONSTRAINT card_tokens_maker_ck
        CHECK ((maker_issuer IS NULL) = (maker_subject IS NULL))
);

CREATE UNIQUE INDEX card_tokens_value_hash_uk ON card_tokens (value_hash);
CREATE INDEX card_tokens_card_key_idx ON card_tokens (card_key);
