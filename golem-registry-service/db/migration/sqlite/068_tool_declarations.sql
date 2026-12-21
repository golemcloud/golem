DROP TABLE deployment_tool_bindings;
DROP TABLE deployment_registered_tools;

ALTER TABLE deployment_tool_middleware_snapshots ADD COLUMN declaration_chains BYTEA NOT NULL;
ALTER TABLE deployment_tool_middleware_snapshots DROP COLUMN compiled_chains;

CREATE TABLE tool_declaration_revisions
(
    environment_id UUID NOT NULL,
    tool_name TEXT NOT NULL,
    declaration_revision_id BIGINT NOT NULL,
    fingerprint BYTEA NOT NULL,
    tool_release_id UUID,
    shell BOOLEAN NOT NULL,
    source_kind SMALLINT NOT NULL,
    component_id UUID,
    component_revision_id BIGINT,
    component_name TEXT,
    host_tool_id TEXT,
    implementation_version TEXT,
    owner_account_id UUID NOT NULL,
    owner_account_email TEXT NOT NULL,
    tool_definition BYTEA NOT NULL,
    configuration BYTEA NOT NULL,
    initial_card BYTEA,
    declaration_middlewares BYTEA NOT NULL,
    metadata_version TEXT NOT NULL,
    metadata_digest BYTEA NOT NULL,
    CONSTRAINT tool_declaration_revisions_pk PRIMARY KEY (environment_id, tool_name, declaration_revision_id),
    CONSTRAINT tool_declaration_revisions_fingerprint_uk UNIQUE (environment_id, tool_name, fingerprint),
    CONSTRAINT tool_declaration_revisions_environment_fk FOREIGN KEY (environment_id) REFERENCES environments,
    CONSTRAINT tool_declaration_revisions_component_revision_fk FOREIGN KEY (component_id, component_revision_id) REFERENCES component_revisions (component_id, revision_id),
    CONSTRAINT tool_declaration_revisions_release_fk FOREIGN KEY (tool_release_id) REFERENCES tool_releases,
    CONSTRAINT tool_declaration_revisions_owner_fk FOREIGN KEY (owner_account_id) REFERENCES accounts,
    CONSTRAINT tool_declaration_revisions_source_check CHECK (
        (source_kind = 0 AND component_id IS NOT NULL AND component_revision_id IS NOT NULL AND component_name IS NOT NULL AND host_tool_id IS NULL AND implementation_version IS NULL)
        OR (source_kind = 1 AND component_id IS NULL AND component_revision_id IS NULL AND component_name IS NULL AND host_tool_id IS NOT NULL AND implementation_version IS NOT NULL)
    )
);

CREATE INDEX tool_declaration_revisions_component_idx ON tool_declaration_revisions (component_id, component_revision_id);
CREATE INDEX tool_declaration_revisions_release_idx ON tool_declaration_revisions (tool_release_id);

CREATE TABLE deployment_registered_tools
(
    environment_id UUID NOT NULL,
    deployment_revision_id BIGINT NOT NULL,
    tool_name TEXT NOT NULL,
    declaration_revision_id BIGINT NOT NULL,
    published BOOLEAN NOT NULL,
    deployment_hash BYTEA,
    CONSTRAINT deployment_registered_tools_pk PRIMARY KEY (environment_id, deployment_revision_id, tool_name),
    CONSTRAINT deployment_registered_tools_deployment_fk FOREIGN KEY (environment_id, deployment_revision_id) REFERENCES deployment_revisions (environment_id, revision_id),
    CONSTRAINT deployment_registered_tools_declaration_fk FOREIGN KEY (environment_id, tool_name, declaration_revision_id) REFERENCES tool_declaration_revisions (environment_id, tool_name, declaration_revision_id)
);

CREATE INDEX deployment_registered_tools_declaration_idx ON deployment_registered_tools (environment_id, tool_name, declaration_revision_id, deployment_revision_id);

CREATE TABLE deployment_tool_bindings
(
    environment_id UUID NOT NULL,
    deployment_revision_id BIGINT NOT NULL,
    binding_owner TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    CONSTRAINT deployment_tool_bindings_pk PRIMARY KEY (environment_id, deployment_revision_id, binding_owner, tool_name),
    CONSTRAINT deployment_tool_bindings_tool_fk FOREIGN KEY (environment_id, deployment_revision_id, tool_name) REFERENCES deployment_registered_tools (environment_id, deployment_revision_id, tool_name)
);

CREATE INDEX deployment_tool_bindings_tool_idx ON deployment_tool_bindings (environment_id, deployment_revision_id, tool_name, binding_owner);
