CREATE TABLE agent_secret_oauth (
    agent_secret_id UUID NOT NULL,
    definition_id UUID NOT NULL,
    definition JSONB NOT NULL,
    status TEXT NOT NULL,
    generation UUID NOT NULL,
    grant_secrets BYTEA,
    access_expires_at TIMESTAMP,
    refresh_claimed_at TIMESTAMP,
    usable_from_revision BIGINT,
    consent_id UUID,
    consent_state_hash BYTEA,
    consent_expires_at TIMESTAMP,
    consent_secrets BYTEA,
    CONSTRAINT agent_secret_oauth_pk PRIMARY KEY (agent_secret_id),
    CONSTRAINT agent_secret_oauth_agent_secrets_fk FOREIGN KEY (agent_secret_id) REFERENCES agent_secrets,
    CONSTRAINT agent_secret_oauth_status_ck CHECK
        (status IN ('pending-consent', 'granted', 'refreshing', 'reauthorization-required', 'disconnected')),
    CONSTRAINT agent_secret_oauth_grant_ck CHECK
        ((status IN ('granted', 'refreshing')) = (grant_secrets IS NOT NULL)),
    CONSTRAINT agent_secret_oauth_claim_ck CHECK
        ((status = 'refreshing') = (refresh_claimed_at IS NOT NULL))
);

CREATE UNIQUE INDEX agent_secret_oauth_consent_state_hash_uk
    ON agent_secret_oauth (consent_state_hash) WHERE consent_state_hash IS NOT NULL;
