DROP TABLE agent_secret_revisions;
DROP TABLE agent_secrets;

CREATE TABLE managed_values
(
    managed_value_id UUID NOT NULL,
    kind TEXT NOT NULL,
    environment_id UUID NOT NULL,
    path JSONB NOT NULL,
    schema_data BYTEA NOT NULL,
    created_at TIMESTAMP NOT NULL,
    updated_at TIMESTAMP NOT NULL,
    deleted_at TIMESTAMP,
    modified_by UUID NOT NULL,
    current_revision_id BIGINT NOT NULL,
    owner_kind TEXT NOT NULL,
    agent_id UUID,
    agent_fingerprint UUID,
    agent_type BIGINT,
    tool_name TEXT,

    CONSTRAINT managed_values_pk PRIMARY KEY (managed_value_id),
    CONSTRAINT managed_values_environments_fk FOREIGN KEY (environment_id) REFERENCES environments,
    CONSTRAINT managed_values_kind_check CHECK (kind IN ('public', 'secret')),
    CONSTRAINT managed_values_public_owner_check CHECK (kind <> 'public' OR owner_kind = 'environment'),
    CONSTRAINT managed_values_owner_kind_check CHECK (owner_kind IN ('environment', 'agent', 'tool')),
    CONSTRAINT managed_values_owner_fields_check
        CHECK (
            (owner_kind = 'environment' AND agent_id IS NULL AND agent_fingerprint IS NULL
                AND agent_type IS NULL AND tool_name IS NULL)
            OR (owner_kind = 'agent' AND agent_id IS NOT NULL AND agent_fingerprint IS NOT NULL
                AND agent_type IS NOT NULL AND tool_name IS NULL)
            OR (owner_kind = 'tool' AND agent_id IS NULL AND agent_fingerprint IS NULL
                AND agent_type IS NULL AND tool_name IS NOT NULL)
        ),
    CONSTRAINT managed_values_agent_type_check CHECK (agent_type BETWEEN 1 AND 4294967295)
);

-- Public values and environment-owned secrets share one path namespace, so kind is not in the key.
CREATE UNIQUE INDEX managed_values_environment_path_uk ON managed_values (environment_id, path)
    WHERE deleted_at IS NULL AND owner_kind = 'environment';
CREATE UNIQUE INDEX managed_values_agent_path_uk
    ON managed_values (environment_id, agent_id, agent_fingerprint, path)
    WHERE deleted_at IS NULL AND owner_kind = 'agent';
CREATE UNIQUE INDEX managed_values_tool_path_uk ON managed_values (environment_id, tool_name, path)
    WHERE deleted_at IS NULL AND owner_kind = 'tool';

CREATE INDEX managed_values_environment_agent_idx
    ON managed_values (environment_id, agent_id, agent_fingerprint);
CREATE INDEX managed_values_environment_agent_type_idx ON managed_values (environment_id, agent_type);
CREATE INDEX managed_values_environment_tool_idx ON managed_values (environment_id, tool_name);

CREATE TABLE managed_value_revisions
(
    managed_value_id UUID NOT NULL,
    revision_id BIGINT NOT NULL,
    created_at TIMESTAMP NOT NULL,
    created_by UUID NOT NULL,
    deleted BOOLEAN NOT NULL,

    CONSTRAINT managed_value_revisions_pk PRIMARY KEY (managed_value_id, revision_id),
    CONSTRAINT managed_value_revisions_managed_values_fk
        FOREIGN KEY (managed_value_id) REFERENCES managed_values
);

-- In both payload tables a NULL value_data means that the revision is uninitialized. A deletion
-- revision has no payload row.
CREATE TABLE public_config_revision_values
(
    managed_value_id UUID NOT NULL,
    revision_id BIGINT NOT NULL,
    value_data BYTEA,

    CONSTRAINT public_config_revision_values_pk PRIMARY KEY (managed_value_id, revision_id),
    CONSTRAINT public_config_revision_values_revisions_fk
        FOREIGN KEY (managed_value_id, revision_id)
            REFERENCES managed_value_revisions (managed_value_id, revision_id)
);

CREATE TABLE secret_revision_values
(
    managed_value_id UUID NOT NULL,
    revision_id BIGINT NOT NULL,
    value_data BYTEA,
    destinations JSONB NOT NULL,

    CONSTRAINT secret_revision_values_pk PRIMARY KEY (managed_value_id, revision_id),
    CONSTRAINT secret_revision_values_revisions_fk
        FOREIGN KEY (managed_value_id, revision_id)
            REFERENCES managed_value_revisions (managed_value_id, revision_id)
);
