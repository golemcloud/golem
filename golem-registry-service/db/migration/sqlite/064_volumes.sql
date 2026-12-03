CREATE TABLE volumes
(
    volume_id           UUID      NOT NULL,
    environment_id      UUID      NOT NULL,
    name                TEXT      NOT NULL,
    current_revision_id BIGINT    NOT NULL,
    deleted_at          TIMESTAMP,
    modified_by         UUID      NOT NULL,

    CONSTRAINT volumes_pk PRIMARY KEY (volume_id),
    CONSTRAINT volumes_environments_fk FOREIGN KEY (environment_id) REFERENCES environments
);

CREATE UNIQUE INDEX volumes_environment_name_uk ON volumes (environment_id, name)
    WHERE deleted_at IS NULL;

CREATE TABLE volume_revisions
(
    volume_id   UUID      NOT NULL,
    revision_id BIGINT    NOT NULL,
    config      TEXT      NOT NULL,
    created_at  TIMESTAMP NOT NULL,
    created_by  UUID      NOT NULL,

    CONSTRAINT volume_revisions_pk PRIMARY KEY (volume_id, revision_id),
    CONSTRAINT volume_revisions_volumes_fk FOREIGN KEY (volume_id) REFERENCES volumes
);
