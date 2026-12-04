CREATE TABLE kv_namespace_expiry (
    namespace  TEXT    NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (namespace)
);

CREATE INDEX idx_kv_namespace_expiry_expires_at
    ON kv_namespace_expiry (expires_at);

CREATE INDEX idx_kv_storage_namespace
    ON kv_storage (namespace);
