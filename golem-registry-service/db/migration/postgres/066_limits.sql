CREATE TABLE limits
(
    target_kind TEXT NOT NULL CHECK (target_kind IN ('account', 'agent-type', 'tool')),
    target_id   TEXT NOT NULL,
    data        TEXT NOT NULL,
    CONSTRAINT limits_pk PRIMARY KEY (target_kind, target_id)
);
