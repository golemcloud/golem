CREATE TABLE kv_namespace_expiry (
    namespace TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    PRIMARY KEY (namespace)
);

CREATE INDEX idx_kv_namespace_expiry_expires_at
    ON kv_namespace_expiry (expires_at);
