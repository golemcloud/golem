// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use golem_common::model::VersionInfo;
use golem_common::model::card::{Card, CardId, CardManagedByRuntimeDerived, StoredCard};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::component_metadata::{ComponentMetadata, KnownExports};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentId, InvocationId, OplogIndex};
use golem_registry_service::api::make_open_api_service;
use golem_registry_service::bootstrap::Services;
use golem_registry_service::config::{
    ComponentCompilationConfig, LoginConfig, RegistryServiceConfig,
};
use golem_registry_service::repo::application::{ApplicationRepo, DbApplicationRepo};
use golem_registry_service::repo::card::{CardRepo, DbCardRepo};
use golem_registry_service::repo::component::{ComponentRepo, DbComponentRepo};
use golem_registry_service::repo::environment::{DbEnvironmentRepo, EnvironmentRepo};
use golem_registry_service::repo::model::application::ApplicationRevisionRecord;
use golem_registry_service::repo::model::audit::DeletableRevisionAuditFields;
use golem_registry_service::repo::model::component::ComponentRevisionRecord;
use golem_registry_service::repo::model::environment::EnvironmentRevisionRecord;
use golem_registry_service::repo::model::hash::SqlBlake3Hash;
use golem_registry_service::repo::registry_change::{
    ChangeEventId, DbRegistryChangeRepo, RegistryChangeEvent, RegistryChangeRepo,
};
use golem_schema::Empty;
use golem_service_base::clients::registry::{
    GrpcRegistryService, GrpcRegistryServiceConfig, RegistryService, RegistryServiceError,
};
use golem_service_base::config::BlobStorageConfig;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::repo::Blob;
use golem_service_support::config::{DbConfig, DbSqliteConfig};
use jiff::Timestamp;
use poem::test::TestClient;
use tempfile::TempDir;
use test_r::{test, timeout};
use tokio::task::JoinSet;

fn runtime_card(card_id: CardId, parent_ids: Vec<CardId>) -> StoredCard {
    StoredCard::Concrete(Card {
        card_id,
        parent_ids,
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    })
}

fn runtime_card_provenance(oplog_index: u64) -> CardManagedByRuntimeDerived {
    CardManagedByRuntimeDerived {
        environment_id: EnvironmentId::new(),
        agent_id: AgentId::from_parts(7, 2),
        invocation_key: InvocationId(uuid::Uuid::from_u128(u128::from(oplog_index))),
        oplog_index: OplogIndex::from_u64(oplog_index),
    }
}

async fn start_registry() -> (
    TempDir,
    DbSqliteConfig,
    JoinSet<Result<(), anyhow::Error>>,
    u16,
) {
    start_registry_with_issuer(None).await
}

async fn start_registry_with_issuer(
    golem_issuer: Option<golem_common::model::golem_issuer::GolemIssuer>,
) -> (
    TempDir,
    DbSqliteConfig,
    JoinSet<Result<(), anyhow::Error>>,
    u16,
) {
    let temp_dir = tempfile::tempdir().unwrap();
    let db_config = DbSqliteConfig {
        database: temp_dir
            .path()
            .join("registry.db")
            .to_string_lossy()
            .into_owned(),
        max_connections: 4,
        foreign_keys: true,
    };
    let config = RegistryServiceConfig {
        golem_issuer,
        grpc: golem_registry_service::config::GrpcApiConfig {
            port: 0,
            ..Default::default()
        },
        db: DbConfig::Sqlite(db_config.clone()),
        login: LoginConfig::Disabled(Empty {}),
        blob_storage: BlobStorageConfig::default_in_memory(),
        component_compilation: ComponentCompilationConfig::Disabled(Empty {}),
        ..Default::default()
    };
    let mut join_set = JoinSet::new();
    let services = golem_registry_service::bootstrap::Services::new_without_component_builtins(
        &config,
        &mut join_set,
    )
    .await
    .unwrap();
    let port = golem_registry_service::grpc::start_grpc_server(
        "127.0.0.1:0".parse().unwrap(),
        &config.grpc,
        &services,
        &mut join_set,
    )
    .await
    .unwrap();

    (temp_dir, db_config, join_set, port)
}

#[test]
#[timeout("120s")]
async fn server_id_survives_a_restart_and_is_unique_to_the_installation() {
    async fn read_version(
        data_dir: &TempDir,
        public_host: &str,
    ) -> (JoinSet<Result<(), anyhow::Error>>, VersionInfo) {
        let config = RegistryServiceConfig {
            golem_issuer: None,
            bind_address: std::net::Ipv4Addr::LOCALHOST.into(),
            grpc: golem_registry_service::config::GrpcApiConfig {
                port: 0,
                ..Default::default()
            },
            db: DbConfig::Sqlite(DbSqliteConfig {
                database: data_dir.path().join("registry.db").to_str().unwrap().into(),
                max_connections: 4,
                foreign_keys: true,
            }),
            login: LoginConfig::Disabled(Empty {}),
            blob_storage: BlobStorageConfig::default_in_memory(),
            component_compilation: ComponentCompilationConfig::Disabled(Empty {}),
            ..Default::default()
        };
        let mut tasks = JoinSet::new();
        let services = Services::new_without_component_builtins(&config, &mut tasks)
            .await
            .unwrap();
        let grpc_port = golem_registry_service::grpc::start_grpc_server(
            config.grpc_addr(),
            &config.grpc,
            &services,
            &mut tasks,
        )
        .await
        .unwrap();
        let api = TestClient::new(make_open_api_service(&services));
        let response = api.get("/version").header("Host", public_host).send().await;
        response.assert_status_is_ok();
        let version: VersionInfo = response.0.into_body().into_json().await.unwrap();

        let issuer = registry_client(grpc_port).get_golem_issuer().await.unwrap();
        assert!(issuer.is_generated());
        assert_eq!(version.server_id, issuer.as_str());
        assert_eq!(version.version, golem_common::golem_version());
        (tasks, version)
    }

    let original_dir = tempfile::tempdir().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let (mut original, before) = read_version(&original_dir, "first.example").await;
    original.shutdown().await;

    let (_restarted, after) = read_version(&original_dir, "second.example").await;
    let (_other, independent) = read_version(&other_dir, "second.example").await;
    assert_eq!(before.server_id, after.server_id);
    assert_ne!(after.server_id, independent.server_id);
}

fn registry_client(port: u16) -> GrpcRegistryService {
    GrpcRegistryService::new(&GrpcRegistryServiceConfig {
        host: "127.0.0.1".to_string(),
        port,
        ..Default::default()
    })
}

#[test]
#[timeout("120s")]
async fn environment_owner_grpc_tracks_current_names_and_refuses_deleted_parents() {
    use golem_common::model::environment::EnvironmentIdentity;
    use golem_registry_service::repo::account::{AccountRepo, DbAccountRepo};

    let (_temp_dir, db_config, mut join_set, port) = start_registry().await;
    let client = registry_client(port);
    let pool = SqlitePool::configured(&db_config).await.unwrap();
    let apps = DbApplicationRepo::new(pool.clone());
    let accounts = DbAccountRepo::new(pool.clone());
    let environments = DbEnvironmentRepo::new(pool);
    let config = RegistryServiceConfig::default();
    let owner = config.initial_accounts["root"].id.0;
    let mut app = ApplicationRevisionRecord {
        application_id: uuid::Uuid::new_v4(),
        revision_id: 0,
        name: "old-app".into(),
        audit: DeletableRevisionAuditFields::new(owner),
    };
    apps.create(owner, app.clone()).await.unwrap();
    let id = EnvironmentId::new();
    let mut env = EnvironmentRevisionRecord {
        environment_id: id.0,
        revision_id: 0,
        name: "old-env".into(),
        audit: DeletableRevisionAuditFields::new(owner),
        compatibility_check: true,
        tool_compatibility_mode: "structural-subtype".into(),
        version_check: true,
        security_overrides: false,
        hash: SqlBlake3Hash::empty(),
    };
    environments
        .create(
            app.application_id,
            env.clone(),
            crate::repo::test_environment_default_card_record(id.0),
        )
        .await
        .unwrap();
    let initial = client.get_environment_owner(id).await.unwrap();
    assert_eq!(initial.environment_id, id);
    assert_eq!(initial.account_id.0, owner);
    assert_eq!(initial.application_id.0, app.application_id);
    assert_eq!(initial.application_name.0, "old-app");
    assert_eq!(initial.environment_name.0, "old-env");

    env.revision_id += 1;
    env.name = "new-env".into();
    environments.update(env.clone()).await.unwrap();
    let replacement_id = EnvironmentId::new();
    environments
        .create(
            app.application_id,
            EnvironmentRevisionRecord {
                environment_id: replacement_id.0,
                revision_id: 0,
                name: "old-env".into(),
                ..env.clone()
            },
            crate::repo::test_environment_default_card_record(replacement_id.0),
        )
        .await
        .unwrap();
    app.revision_id += 1;
    app.name = "new-app".into();
    apps.update(app.clone()).await.unwrap();
    let reused_app = apps
        .create(
            owner,
            ApplicationRevisionRecord {
                application_id: uuid::Uuid::new_v4(),
                revision_id: 0,
                name: "old-app".into(),
                ..app.clone()
            },
        )
        .await
        .unwrap();
    let reused_id = EnvironmentId::new();
    environments
        .create(
            reused_app.revision.application_id,
            EnvironmentRevisionRecord {
                environment_id: reused_id.0,
                revision_id: 0,
                name: "old-env".into(),
                ..env.clone()
            },
            crate::repo::test_environment_default_card_record(reused_id.0),
        )
        .await
        .unwrap();
    assert!(client.get_environment_owner(reused_id).await.is_ok());
    assert_eq!(
        client.get_environment_owner(id).await.unwrap(),
        EnvironmentIdentity {
            application_name: "new-app".try_into().unwrap(),
            environment_name: "new-env".try_into().unwrap(),
            ..initial.clone()
        }
    );
    assert_eq!(
        client.get_environment_owner(replacement_id).await.unwrap(),
        EnvironmentIdentity {
            environment_id: replacement_id,
            application_name: "new-app".try_into().unwrap(),
            environment_name: "old-env".try_into().unwrap(),
            ..initial
        }
    );

    env.revision_id += 1;
    // The uncached RPC must observe deletions without notification delivery.
    let _ = environments.delete(env).await.unwrap();
    assert!(matches!(
        client.get_environment_owner(id).await,
        Err(RegistryServiceError::NotFound(_))
    ));
    app.revision_id += 1;
    let _ = apps.delete(app).await.unwrap();
    assert!(matches!(
        client.get_environment_owner(replacement_id).await,
        Err(RegistryServiceError::NotFound(_))
    ));
    assert!(matches!(
        client.get_environment_owner(EnvironmentId::new()).await,
        Err(RegistryServiceError::NotFound(_))
    ));
    let mut account = accounts.get_by_id(owner).await.unwrap().unwrap().revision;
    account.revision_id += 1;
    account.audit = DeletableRevisionAuditFields::deletion(owner);
    let _ = accounts.delete(account).await.unwrap();
    assert!(matches!(
        client.get_environment_owner(reused_id).await,
        Err(RegistryServiceError::NotFound(_))
    ));
    join_set.abort_all();
}

#[test]
#[timeout("120s")]
async fn every_client_gets_the_one_generated_golem_issuer_of_the_registry() {
    let (_temp_dir, _db_config, _join_set, port) = start_registry().await;
    let first = registry_client(port).get_golem_issuer().await.unwrap();
    assert!(first.is_generated());
    assert_eq!(
        registry_client(port).get_golem_issuer().await.unwrap(),
        first
    );
}

#[test]
#[timeout("120s")]
async fn a_configured_golem_issuer_is_what_the_registry_gives() {
    let configured: golem_common::model::golem_issuer::GolemIssuer =
        "https://id.acme.example".parse().unwrap();
    let (_temp_dir, _db_config, _join_set, port) =
        start_registry_with_issuer(Some(configured.clone())).await;
    assert_eq!(
        registry_client(port).get_golem_issuer().await.unwrap(),
        configured
    );
}

#[test]
#[timeout("120s")]
async fn component_grpc_metadata_retains_deleted_revisions_and_tombstones() {
    let temp_dir = tempfile::tempdir().unwrap();
    let db_config = DbSqliteConfig {
        database: temp_dir
            .path()
            .join("registry.db")
            .to_string_lossy()
            .into_owned(),
        max_connections: 4,
        foreign_keys: true,
    };
    let config = RegistryServiceConfig {
        db: DbConfig::Sqlite(db_config.clone()),
        login: LoginConfig::Disabled(Empty {}),
        blob_storage: BlobStorageConfig::default_in_memory(),
        component_compilation: ComponentCompilationConfig::Disabled(Empty {}),
        ..Default::default()
    };
    let mut join_set = JoinSet::new();
    let services = golem_registry_service::bootstrap::Services::new_without_component_builtins(
        &config,
        &mut join_set,
    )
    .await
    .unwrap();
    let port = golem_registry_service::grpc::start_grpc_server(
        "127.0.0.1:0".parse().unwrap(),
        &config.grpc,
        &services,
        &mut join_set,
    )
    .await
    .unwrap();
    let client = registry_client(port);
    let pool = SqlitePool::configured(&db_config).await.unwrap();
    let owner = config.initial_accounts["root"].id.0;
    let application_id = uuid::Uuid::new_v4();
    DbApplicationRepo::new(pool.clone())
        .create(
            owner,
            ApplicationRevisionRecord {
                application_id,
                revision_id: 0,
                name: "historical-read".to_string(),
                audit: DeletableRevisionAuditFields::new(owner),
            },
        )
        .await
        .unwrap();
    let environment_id = EnvironmentId::new();
    DbEnvironmentRepo::new(pool.clone())
        .create(
            application_id,
            EnvironmentRevisionRecord {
                environment_id: environment_id.0,
                revision_id: 0,
                name: "test".to_string(),
                audit: DeletableRevisionAuditFields::new(owner),
                compatibility_check: true,
                tool_compatibility_mode: "structural-subtype".to_string(),
                version_check: true,
                security_overrides: true,
                hash: SqlBlake3Hash::empty(),
            },
            crate::repo::test_environment_default_card_record(environment_id.0),
        )
        .await
        .unwrap();
    let component_id = ComponentId::new();
    let component_repo = DbComponentRepo::new(pool);
    component_repo
        .create(
            environment_id.0,
            "component",
            ComponentRevisionRecord {
                component_id: component_id.0,
                revision_id: 0,
                hash: SqlBlake3Hash::empty(),
                audit: DeletableRevisionAuditFields::new(owner),
                size: 17.into(),
                metadata: Blob::new(ComponentMetadata::from_parts(
                    KnownExports::default(),
                    vec![],
                    vec![],
                    Default::default(),
                )),
                object_store_key: "missing-binary".to_string(),
                binary_hash: SqlBlake3Hash::empty(),
                package_metadata: None,
            },
            vec![],
        )
        .await
        .unwrap();
    let original = client
        .get_component_metadata(component_id, ComponentRevision::INITIAL)
        .await
        .unwrap();
    let tombstone = ComponentRevision::INITIAL.next().unwrap();
    let _deleted = component_repo
        .delete(owner, component_id.0, tombstone.into())
        .await
        .unwrap();

    for revision in [ComponentRevision::INITIAL, tombstone] {
        let retained = client
            .get_component_metadata(component_id, revision)
            .await
            .unwrap();
        assert_eq!(retained.id, component_id);
        assert_eq!(retained.revision, revision);
        if revision == ComponentRevision::INITIAL {
            assert_eq!(retained.component_size, 17);
            assert_eq!(retained.metadata, original.metadata);
        } else {
            assert_eq!(retained.component_size, 0);
        }
        assert!(matches!(
            client.download_component(component_id, revision).await,
            Err(RegistryServiceError::NotFound(_))
        ));
    }
    join_set.abort_all();
}

#[test]
#[timeout("120s")]
async fn runtime_card_grpc_lifecycle_is_shared_across_executor_clients() {
    let (_temp_dir, db_config, mut join_set, port) = start_registry().await;
    let writer = registry_client(port);
    let reader = registry_client(port);

    let parent_id = CardId::new();
    writer
        .create_runtime_card(
            runtime_card(parent_id, Vec::new()),
            runtime_card_provenance(1),
        )
        .await
        .unwrap();

    let card_id = CardId::new();
    let card = runtime_card(card_id, vec![parent_id]);
    let provenance = runtime_card_provenance(2);
    let created = writer
        .create_runtime_card(card.clone(), provenance.clone())
        .await
        .unwrap();

    assert_eq!(
        writer
            .create_runtime_card(card.clone(), provenance.clone())
            .await
            .unwrap(),
        created
    );
    assert_eq!(
        writer
            .create_runtime_card(created.clone(), provenance.clone())
            .await
            .unwrap(),
        created
    );

    let mut conflicting = card.clone().into_concrete().unwrap();
    conflicting.expires_at = Some(Timestamp::now() + jiff::SignedDuration::from_hours(24));
    assert!(matches!(
        writer
            .create_runtime_card(conflicting.into(), provenance)
            .await,
        Err(RegistryServiceError::AlreadyExists(_))
    ));

    assert_eq!(
        reader.batch_get_cards(vec![card_id]).await.unwrap(),
        vec![created]
    );

    let missing_parent_card_id = CardId::new();
    assert!(matches!(
        writer
            .create_runtime_card(
                runtime_card(missing_parent_card_id, vec![CardId::new()]),
                runtime_card_provenance(3),
            )
            .await,
        Err(RegistryServiceError::NotFound(_))
    ));
    assert!(
        reader
            .batch_get_cards(vec![missing_parent_card_id])
            .await
            .unwrap()
            .is_empty()
    );

    let revoked_parent_id = CardId::new();
    writer
        .create_runtime_card(
            runtime_card(revoked_parent_id, Vec::new()),
            runtime_card_provenance(4),
        )
        .await
        .unwrap();
    let card_repo = DbCardRepo::logged(SqlitePool::configured(&db_config).await.unwrap());
    let _ = card_repo.delete(revoked_parent_id).await.unwrap();

    assert!(matches!(
        writer
            .create_runtime_card(
                runtime_card(revoked_parent_id, Vec::new()),
                runtime_card_provenance(4),
            )
            .await,
        Err(RegistryServiceError::RuntimeCardRevoked(_))
    ));

    let revoked_parent_card_id = CardId::new();
    assert!(matches!(
        writer
            .create_runtime_card(
                runtime_card(revoked_parent_card_id, vec![revoked_parent_id]),
                runtime_card_provenance(5),
            )
            .await,
        Err(RegistryServiceError::NotFound(_))
    ));
    assert!(
        reader
            .batch_get_cards(vec![revoked_parent_card_id])
            .await
            .unwrap()
            .is_empty()
    );

    let sibling_id = CardId::new();
    writer
        .create_runtime_card(
            runtime_card(sibling_id, vec![parent_id]),
            runtime_card_provenance(6),
        )
        .await
        .unwrap();
    let diamond_id = CardId::new();
    writer
        .create_runtime_card(
            runtime_card(diamond_id, vec![card_id, sibling_id]),
            runtime_card_provenance(7),
        )
        .await
        .unwrap();

    let mut expected_revoked = vec![parent_id, card_id, sibling_id, diamond_id];
    expected_revoked.sort_unstable();
    assert_eq!(
        writer.revoke_card(parent_id).await.unwrap(),
        expected_revoked
    );
    let registry_change_repo =
        DbRegistryChangeRepo::new(SqlitePool::configured(&db_config).await.unwrap());
    let events = registry_change_repo
        .get_events_since(ChangeEventId(0))
        .await
        .unwrap();
    let emitted_card_ids = events
        .into_iter()
        .find_map(|event| match event {
            RegistryChangeEvent::CardRevoked { card_ids, .. }
                if card_ids.contains(&parent_id.0) =>
            {
                Some(card_ids)
            }
            _ => None,
        })
        .expect("atomic DAG revoke must emit a card revocation event");
    assert_eq!(
        emitted_card_ids,
        expected_revoked
            .iter()
            .map(|card_id| card_id.0)
            .collect::<Vec<_>>()
    );
    assert!(
        reader
            .batch_get_cards(expected_revoked.clone())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        writer.revoke_card(parent_id).await,
        Err(RegistryServiceError::NotFound(_))
    ));

    join_set.abort_all();
}

#[test]
#[timeout("120s")]
async fn revoked_runtime_card_cannot_be_resurrected_by_an_identical_create_retry() {
    let (_temp_dir, _db_config, mut join_set, port) = start_registry().await;
    let client = registry_client(port);

    let parent_id = CardId::new();
    client
        .create_runtime_card(
            runtime_card(parent_id, Vec::new()),
            runtime_card_provenance(1),
        )
        .await
        .unwrap();

    let card_id = CardId::new();
    let card = runtime_card(card_id, vec![parent_id]);
    let provenance = runtime_card_provenance(2);
    client
        .create_runtime_card(card.clone(), provenance.clone())
        .await
        .unwrap();
    assert_eq!(client.revoke_card(card_id).await.unwrap(), vec![card_id]);

    let retry = client.create_runtime_card(card, provenance).await;
    let cards = client.batch_get_cards(vec![card_id]).await.unwrap();
    assert!(
        retry.is_err() && cards.is_empty(),
        "an idempotent retry must not make a revoked deterministic card ID live again: retry={retry:?}, cards={cards:?}"
    );

    join_set.abort_all();
}

#[test]
#[timeout("120s")]
async fn runtime_card_creation_rejects_an_expired_parent() {
    let (_temp_dir, _db_config, mut join_set, port) = start_registry().await;
    let client = registry_client(port);

    let parent_id = CardId::new();
    let mut parent = runtime_card(parent_id, Vec::new()).into_concrete().unwrap();
    parent.expires_at = Some(Timestamp::now() + jiff::SignedDuration::from_millis(100));
    client
        .create_runtime_card(parent.into(), runtime_card_provenance(1))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let child_id = CardId::new();
    let creation = client
        .create_runtime_card(
            runtime_card(child_id, vec![parent_id]),
            runtime_card_provenance(2),
        )
        .await;
    let cards = client.batch_get_cards(vec![child_id]).await.unwrap();
    assert!(
        creation.is_err() && cards.is_empty(),
        "runtime card creation must validate that every parent is live: creation={creation:?}, cards={cards:?}"
    );

    join_set.abort_all();
}

#[test]
#[timeout("120s")]
async fn an_audit_record_sent_over_grpc_waits_once_in_the_staging_table() {
    use golem_common::model::account::AccountId;
    use golem_common::model::application::ApplicationId;
    use golem_common::model::authority::{
        AuthorizationRequest, CatalogOperation, Decision, Denial, EnvironmentTarget, Operation,
        Resource, Target,
    };
    use golem_common::model::caller::Caller;
    use golem_registry_service::repo::audit_staging::{AuditStagingRepo, DbAuditStagingRepo};
    use golem_service_base::model::auth::audit::{AuditContext, AuditRecord, AuditSink};
    use golem_service_base::model::auth::surface::Surface;

    let (_temp_dir, db_config, _join_set, port) = start_registry().await;
    let sink: std::sync::Arc<dyn AuditSink> = std::sync::Arc::new(registry_client(port));
    let request = AuthorizationRequest::new(
        Caller::anonymous(),
        Operation::single(
            CatalogOperation::ListAgents,
            Resource::None,
            Target::Environment(EnvironmentTarget {
                account_id: AccountId::new(),
                application_id: ApplicationId::new(),
                environment_id: EnvironmentId::new(),
            }),
        )
        .unwrap(),
    );
    let record = AuditRecord::new(
        &request,
        &Decision::Deny(Denial::SignInRequired { scheme: None }),
        &AuditContext::new(Surface::Rest),
    );

    sink.record(record.clone()).await.unwrap();
    // A sender that lost the answer sends the same record again.
    sink.record(record.clone()).await.unwrap();

    let staging = DbAuditStagingRepo::new(SqlitePool::configured(&db_config).await.unwrap());
    let row = staging.get(record.event_id).await.unwrap().unwrap();
    assert_eq!(row.to_audit_record().unwrap(), record);
}

async fn start_secret_test_registry() -> (
    TempDir,
    RegistryServiceConfig,
    golem_registry_service::bootstrap::Services,
    JoinSet<Result<(), anyhow::Error>>,
    u16,
) {
    let temp_dir = tempfile::tempdir().unwrap();
    let db_config = DbSqliteConfig {
        database: temp_dir
            .path()
            .join("registry.db")
            .to_string_lossy()
            .into_owned(),
        max_connections: 4,
        foreign_keys: true,
    };
    let config = RegistryServiceConfig {
        db: DbConfig::Sqlite(db_config.clone()),
        login: LoginConfig::Disabled(Empty {}),
        blob_storage: BlobStorageConfig::default_in_memory(),
        component_compilation: ComponentCompilationConfig::Disabled(Empty {}),
        ..Default::default()
    };
    let mut join_set = JoinSet::new();
    let services = golem_registry_service::bootstrap::Services::new_without_component_builtins(
        &config,
        &mut join_set,
    )
    .await
    .unwrap();
    let port = golem_registry_service::grpc::start_grpc_server(
        "127.0.0.1:0".parse().unwrap(),
        &config.grpc,
        &services,
        &mut join_set,
    )
    .await
    .unwrap();
    (temp_dir, config, services, join_set, port)
}

#[test]
#[timeout("120s")]
async fn agent_secret_grpc_revision_modes_and_environment_catalog() {
    use golem_common::model::AgentFingerprint;
    use golem_common::model::agent_secret::{
        AgentSecretCreation, AgentSecretId, AgentSecretOwner, AgentSecretPath, AgentSecretReadMode,
        AgentSecretRevision, AgentSecretRevisionSelector, AgentSecretUpdate,
        CanonicalAgentSecretPath, SecretDestination,
    };
    use golem_common::model::application::ApplicationName;
    use golem_common::model::card::owner::EnvironmentOwnerPattern;
    use golem_common::model::card::{
        ClassPermissionTarget, EffectiveSurface, EnvironmentAgentSecretResourcePattern,
        EnvironmentAgentSecretVerb, GrantSurface, PermissionTarget,
    };
    use golem_common::model::environment::EnvironmentName;
    use golem_common::model::optional_field_update::OptionalFieldUpdate;
    use golem_common::model::tool::ToolName;
    use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue};
    use golem_registry_service::repo::agent_secret::{AgentSecretRepo, DbAgentSecretRepo};
    use golem_registry_service::repo::model::agent_secrets::AgentSecretCreationRecord;
    use golem_registry_service::services::agent_secret::AgentSecretError;
    use golem_service_base::model::auth::AuthCtx;

    let (_temp_dir, config, services, mut join_set, port) = start_secret_test_registry().await;
    let client = registry_client(port);
    let DbConfig::Sqlite(db_config) = &config.db else {
        unreachable!()
    };
    let pool = SqlitePool::configured(db_config).await.unwrap();
    let account_id = config.initial_accounts["root"].id;
    let application_id = uuid::Uuid::new_v4();
    DbApplicationRepo::new(pool.clone())
        .create(
            account_id.0,
            ApplicationRevisionRecord {
                application_id,
                revision_id: 0,
                name: "secret-revisions".to_string(),
                audit: DeletableRevisionAuditFields::new(account_id.0),
            },
        )
        .await
        .unwrap();
    let environment_id = EnvironmentId::new();
    DbEnvironmentRepo::new(pool.clone())
        .create(
            application_id,
            EnvironmentRevisionRecord {
                environment_id: environment_id.0,
                revision_id: 0,
                name: "test".to_string(),
                audit: DeletableRevisionAuditFields::new(account_id.0),
                compatibility_check: true,
                tool_compatibility_mode: "structural-subtype".to_string(),
                version_check: true,
                security_overrides: true,
                hash: SqlBlake3Hash::empty(),
            },
            crate::repo::test_environment_default_card_record(environment_id.0),
        )
        .await
        .unwrap();

    let auth = AuthCtx::system();
    let service = &services.agent_secret_service;
    let path = CanonicalAgentSecretPath(vec!["stripe".to_string()]);
    let a: SecretDestination = "https://a.example.com".parse().unwrap();
    let b: SecretDestination = "https://b.example.com".parse().unwrap();
    let r1 = service
        .create(
            environment_id,
            AgentSecretCreation {
                path: AgentSecretPath(path.0.clone()),
                secret_type: SchemaGraph::anonymous(SchemaType::string()),
                secret_value: Some(SchemaValue::String("original".to_string())),
                oauth: None,
            },
            vec!["HTTPS://A.EXAMPLE.COM.:443/".parse().unwrap(), a.clone()],
            &auth,
        )
        .await
        .unwrap();
    assert_eq!(r1.destinations, vec![a.clone()]);
    let secret_auth = |verbs: Vec<EnvironmentAgentSecretVerb>| {
        AuthCtx::agent_with_effective_surface(
            account_id,
            config.initial_accounts["root"].email.clone(),
            EffectiveSurface {
                source_card_ids: vec![],
                lower: vec![GrantSurface {
                    positive: verbs
                        .into_iter()
                        .map(|verb| {
                            PermissionTarget::EnvironmentAgentSecret(ClassPermissionTarget {
                                verb: Some(verb),
                                owner: EnvironmentOwnerPattern::Environment {
                                    account: config.initial_accounts["root"].email.clone(),
                                    application: ApplicationName("secret-revisions".to_string()),
                                    environment: EnvironmentName("test".to_string()),
                                },
                                resource: EnvironmentAgentSecretResourcePattern::Any,
                            })
                        })
                        .collect(),
                    negative: vec![],
                }],
                upper: vec![],
            },
        )
    };
    let view_only = secret_auth(vec![EnvironmentAgentSecretVerb::View]);
    service.get(r1.id, &view_only).await.unwrap();
    assert!(matches!(
        service
            .update_destinations(r1.id, r1.revision, vec![b.clone()], &view_only)
            .await,
        Err(AgentSecretError::Unauthorized(_))
    ));
    let writer = secret_auth(vec![
        EnvironmentAgentSecretVerb::View,
        EnvironmentAgentSecretVerb::Update,
    ]);
    let r2 = service
        .update_destinations(r1.id, r1.revision, vec![b.clone(), b.clone()], &writer)
        .await
        .unwrap();
    assert_eq!(r2.secret_value, r1.secret_value);
    assert!(matches!(
        service
            .update_destinations(r1.id, r1.revision, vec![], &auth)
            .await,
        Err(AgentSecretError::ConcurrentModification)
    ));
    let r3 = service
        .update(
            r1.id,
            AgentSecretUpdate {
                current_revision: r2.revision,
                secret_value: OptionalFieldUpdate::Set(SchemaValue::String("rotated".to_string())),
                oauth: None,
            },
            None,
            &auth,
        )
        .await
        .unwrap();
    assert_eq!(r3.destinations, vec![b.clone()]);
    let r4 = service
        .update(
            r1.id,
            AgentSecretUpdate {
                current_revision: r3.revision,
                secret_value: OptionalFieldUpdate::Set(SchemaValue::String("combined".to_string())),
                oauth: None,
            },
            Some(vec![a.clone()]),
            &writer,
        )
        .await
        .unwrap();
    assert_eq!(r4.revision, r3.revision.next().unwrap());
    for (revision, value, destinations) in [
        (r1.revision, "original", vec![a.clone()]),
        (r2.revision, "original", vec![b.clone()]),
        (r3.revision, "rotated", vec![b.clone()]),
        (r4.revision, "combined", vec![a.clone()]),
    ] {
        let read = client
            .get_agent_secret_revision(
                environment_id,
                AgentSecretOwner::Environment,
                r1.id,
                path.clone(),
                AgentSecretRevisionSelector::Fixed(revision),
                AgentSecretReadMode::Live,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.revision, revision);
        assert_eq!(read.owner, AgentSecretOwner::Environment);
        assert_eq!(read.destinations, destinations);
        assert_eq!(
            read.secret_value,
            Some(SchemaValue::String(value.to_string()))
        );
    }
    let current = client
        .get_agent_secret_revision(
            environment_id,
            AgentSecretOwner::Environment,
            r1.id,
            path.clone(),
            AgentSecretRevisionSelector::Current,
            AgentSecretReadMode::Live,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.revision, r4.revision);
    assert_eq!(current.secret_value, r4.secret_value);
    assert_eq!(current.destinations, vec![a.clone()]);

    let repo = DbAgentSecretRepo::new(pool);
    let agent_id = AgentId::from_parts(7, 19);
    let fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
    let principal_path = CanonicalAgentSecretPath(vec!["principalonly".to_string()]);
    for owner in [
        AgentSecretOwner::Agent {
            agent_id,
            fingerprint,
        },
        AgentSecretOwner::Tool {
            tool_name: ToolName::try_from("test-tool").unwrap(),
        },
    ] {
        let id = AgentSecretId::new();
        let _ = repo
            .create(AgentSecretCreationRecord::new(
                id,
                environment_id,
                owner.clone(),
                principal_path.clone(),
                SchemaGraph::anonymous(SchemaType::string()),
                Some(SchemaValue::String("private".to_string())),
                vec![],
                account_id,
            ))
            .await
            .unwrap();
        for requested_owner in [
            AgentSecretOwner::Environment,
            AgentSecretOwner::Agent {
                agent_id,
                fingerprint: AgentFingerprint(uuid::Uuid::new_v4()),
            },
        ] {
            assert!(
                client
                    .get_agent_secret_revision(
                        environment_id,
                        requested_owner,
                        id,
                        principal_path.clone(),
                        AgentSecretRevisionSelector::Current,
                        AgentSecretReadMode::Live
                    )
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        let read = client
            .get_agent_secret_revision(
                environment_id,
                owner.clone(),
                id,
                principal_path.clone(),
                AgentSecretRevisionSelector::Fixed(AgentSecretRevision::INITIAL),
                AgentSecretReadMode::Live,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.owner, owner);
        assert!(read.destinations.is_empty());
        assert_eq!(
            read.secret_value,
            Some(SchemaValue::String("private".to_string()))
        );
        assert!(
            matches!(service.get(id, &auth).await, Err(AgentSecretError::AgentSecretNotFound(found)) if found == id)
        );
        assert!(matches!(service.update(id, AgentSecretUpdate {
            current_revision: AgentSecretRevision::INITIAL,
            secret_value: OptionalFieldUpdate::Unset, oauth: None,
        }, None, &auth).await, Err(AgentSecretError::AgentSecretNotFound(found)) if found == id));
        assert!(
            matches!(service.update_destinations(id, AgentSecretRevision::INITIAL, vec![], &auth).await,
            Err(AgentSecretError::AgentSecretNotFound(found)) if found == id)
        );
        assert!(
            matches!(service.delete(id, AgentSecretRevision::INITIAL, &auth).await,
            Err(AgentSecretError::AgentSecretNotFound(found)) if found == id)
        );
    }
    let state = client
        .get_current_environment_state(environment_id)
        .await
        .unwrap();
    assert_eq!(state.agent_secrets.len(), 1);
    let listed = state.agent_secrets.get(&path).unwrap();
    assert_eq!(listed.id, r1.id);
    assert_eq!(listed.owner, AgentSecretOwner::Environment);
    assert_eq!(listed.destinations, vec![a]);
    assert_eq!(listed.secret_value, r4.secret_value);

    let deleted = service.delete(r1.id, r4.revision, &auth).await.unwrap();
    assert!(deleted.destinations.is_empty());
    assert!(
        client
            .get_agent_secret_revision(
                environment_id,
                AgentSecretOwner::Environment,
                r1.id,
                path.clone(),
                AgentSecretRevisionSelector::Fixed(r3.revision),
                AgentSecretReadMode::Live
            )
            .await
            .unwrap()
            .is_none()
    );
    let historical = client
        .get_agent_secret_revision(
            environment_id,
            AgentSecretOwner::Environment,
            r1.id,
            path.clone(),
            AgentSecretRevisionSelector::Fixed(r3.revision),
            AgentSecretReadMode::Historical,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(historical.revision, r3.revision);
    assert_eq!(historical.secret_value, r3.secret_value);
    assert_eq!(historical.destinations, vec![b]);
    for mode in [AgentSecretReadMode::Live, AgentSecretReadMode::Historical] {
        assert!(
            client
                .get_agent_secret_revision(
                    environment_id,
                    AgentSecretOwner::Environment,
                    r1.id,
                    path.clone(),
                    AgentSecretRevisionSelector::Current,
                    mode
                )
                .await
                .unwrap()
                .is_none()
        );
    }
    join_set.abort_all();
}

#[test]
#[timeout("120s")]
async fn agent_secret_grpc_returns_oauth_refusals_as_data() {
    use golem_common::model::agent_secret::{
        AgentSecretCreation, AgentSecretOwner, AgentSecretPath, AgentSecretReadMode,
        AgentSecretRevisionSelector, CanonicalAgentSecretPath, OAuthDefinition, OAuthSecretStatus,
    };
    use golem_common::model::application::{ApplicationCreation, ApplicationName};
    use golem_common::model::environment::{EnvironmentCreation, EnvironmentName};
    use golem_common::schema::{SchemaGraph, SchemaType, SchemaValue};
    use golem_mcp_import::oauth::AuthorizationServerMetadata;
    use golem_registry_service::repo::model::oauth_secret::{
        OAuthSecretConsent, OAuthSecretGrant, OAuthSecretToken,
    };
    use golem_registry_service::repo::oauth_secret::{DbOAuthSecretRepo, OAuthSecretRepo};
    use golem_registry_service::services::registry_change_notifier::RequiresNotificationSignalExt;
    use golem_service_base::model::agent_secret::OAuthSecretRefusal;
    use golem_service_base::model::auth::AuthCtx;
    use golem_service_base::repo::SqlDateTime;

    let (_temp_dir, config, services, mut join_set, port) = start_secret_test_registry().await;
    let client = registry_client(port);
    let DbConfig::Sqlite(db_config) = &config.db else {
        unreachable!()
    };
    let auth = AuthCtx::system();
    let account_id = config.initial_accounts["root"].id;
    let application = ApplicationCreation {
        name: ApplicationName("oauth-secrets".to_string()),
    };
    let application = services
        .application_service
        .create(account_id, application, &auth)
        .await
        .unwrap();
    let environment = EnvironmentCreation {
        name: EnvironmentName("test".to_string()),
        compatibility_check: false,
        tool_compatibility_mode: Default::default(),
        version_check: false,
        security_overrides: false,
    };
    let environment = services
        .environment_service
        .create(application.id, environment, &auth)
        .await
        .unwrap();
    // Nothing listens here, so no token request reaches a server.
    let issuer = "https://127.0.0.1:1";
    let creation = AgentSecretCreation {
        path: AgentSecretPath(vec!["github".to_string()]),
        secret_type: SchemaGraph::anonymous(SchemaType::string()),
        secret_value: None,
        oauth: Some(OAuthDefinition {
            authorization_server: issuer.to_string(),
            client_id: "client".to_string(),
            client_secret: None,
            scopes: vec![],
            resource: "https://api.example.com".to_string(),
        }),
    };
    let secret = services
        .agent_secret_service
        .create(environment.id, creation, vec![], &auth)
        .await
        .unwrap();
    let read = async |selector, mode| {
        client
            .get_agent_secret_revision(
                environment.id,
                AgentSecretOwner::Environment,
                secret.id,
                CanonicalAgentSecretPath(vec!["github".to_string()]),
                selector,
                mode,
            )
            .await
            .unwrap()
            .unwrap()
    };
    let current = AgentSecretRevisionSelector::Current;
    let live = AgentSecretReadMode::Live;
    let pending = read(current, live).await;
    assert_eq!(pending.secret_value, None);
    assert_eq!(
        pending.oauth.unwrap().refusal,
        Some(OAuthSecretRefusal::ConsentPending)
    );

    let repo = DbOAuthSecretRepo::new(SqlitePool::configured(db_config).await.unwrap());
    let server = AuthorizationServerMetadata {
        issuer: issuer.to_string(),
        authorization_endpoint: format!("{issuer}/authorize"),
        token_endpoint: format!("{issuer}/token"),
        response_types_supported: vec!["code".to_string()],
        code_challenge_methods_supported: Some(vec!["S256".to_string()]),
        token_endpoint_auth_methods_supported: Some(vec!["none".to_string()]),
        authorization_response_iss_parameter_supported: false,
    };
    let consent = OAuthSecretConsent {
        authorized_by: account_id.0,
        server: server.clone(),
        scopes: vec![],
        redirect_url: "https://callback.example.com".to_string(),
        pkce_verifier: "verifier".to_string(),
    };
    let grant = OAuthSecretGrant {
        authorized_by: account_id.0,
        server,
        scopes: vec![],
        refresh_token: Some("refresh".to_string()),
    };
    let token = OAuthSecretToken {
        access_token: "access".to_string(),
        expires_at: None,
    };
    let id = secret.id.0;
    let definition_id = repo.load(id).await.unwrap().unwrap().definition_id;
    let now = jiff::Timestamp::now();
    let expiry = (now + jiff::SignedDuration::from_mins(5)).into();
    assert!(
        repo.begin_consent(id, definition_id, vec![1], expiry, consent)
            .await
            .unwrap()
    );
    let claim = repo.claim_consent(id, &[1], SqlDateTime::now()).await;
    let consent_id = claim.unwrap().unwrap().consent_id;
    let completed = repo.complete_consent(id, consent_id, grant, token).await;
    assert!(
        completed
            .unwrap()
            .signal_new_events_available(&services.registry_change_notifier)
    );
    let granted = read(current, live).await;
    let access = Some(SchemaValue::String("access".to_string()));
    assert_eq!(granted.secret_value, access);
    let oauth = granted.oauth.unwrap();
    assert_eq!((oauth.access_expires_at, oauth.refusal), (None, None));
    let generation = oauth.grant_generation;

    // A report on an older revision or an older generation does nothing.
    for (revision, generation) in [
        (secret.revision, generation),
        (granted.revision, uuid::Uuid::new_v4()),
    ] {
        client
            .report_agent_secret_unauthorized(secret.id, revision, generation)
            .await
            .unwrap();
        assert_eq!(read(current, live).await.secret_value, access);
    }
    client
        .report_agent_secret_unauthorized(secret.id, granted.revision, generation)
        .await
        .unwrap();
    // The server never receives the refresh token, so each read tries again.
    for _ in 0..2 {
        let refused = read(current, live).await;
        assert_eq!(refused.secret_value, None);
        let oauth = refused.oauth.unwrap();
        assert_eq!(oauth.refusal, Some(OAuthSecretRefusal::TokenEndpoint));
        assert_eq!(oauth.status, OAuthSecretStatus::Granted);
    }
    // Resends and replay read the recorded revision, which never refreshes.
    let fixed = AgentSecretRevisionSelector::Fixed(granted.revision);
    for mode in [live, AgentSecretReadMode::Historical] {
        let read = read(fixed, mode).await;
        assert_eq!(read.secret_value, access);
        assert_eq!(read.oauth.unwrap().refusal, None);
    }
    join_set.abort_all();
}

#[test]
#[timeout("120s")]
async fn agent_secret_grpc_rejects_missing_or_invalid_read_parameters() {
    use golem_api_grpc::proto::golem::registry::v1::{
        GetAgentSecretRevisionRequest, get_agent_secret_revision_request::Revision,
        get_agent_secret_revision_response::Result as ReadResult,
        registry_service_client::RegistryServiceClient, registry_service_error::Error,
    };
    use golem_api_grpc::proto::golem::registry::{
        AgentSecretOwner, AgentSecretReadMode, agent_secret_owner::Owner,
    };
    let (_temp_dir, _config, _services, mut join_set, port) = start_secret_test_registry().await;
    let mut client = RegistryServiceClient::connect(format!("http://127.0.0.1:{port}"))
        .await
        .unwrap();
    let valid = GetAgentSecretRevisionRequest {
        environment_id: Some(EnvironmentId::new().into()),
        agent_secret_id: Some(uuid::Uuid::new_v4().into()),
        path: vec!["secret".to_string()],
        owner: Some(AgentSecretOwner {
            owner: Some(Owner::Environment(())),
        }),
        revision: Some(Revision::Current(())),
        mode: AgentSecretReadMode::Live as i32,
    };
    let response = client
        .get_agent_secret_revision(valid.clone())
        .await
        .unwrap()
        .into_inner();
    assert!(
        matches!(response.result, Some(ReadResult::Success(success)) if success.agent_secret.is_none())
    );
    let mut invalid = vec![];
    for mode in [AgentSecretReadMode::Unspecified as i32, 999] {
        invalid.push(GetAgentSecretRevisionRequest {
            mode,
            ..valid.clone()
        });
    }
    invalid.push(GetAgentSecretRevisionRequest {
        owner: None,
        ..valid.clone()
    });
    invalid.push(GetAgentSecretRevisionRequest {
        owner: Some(AgentSecretOwner { owner: None }),
        ..valid.clone()
    });
    invalid.push(GetAgentSecretRevisionRequest {
        revision: None,
        ..valid.clone()
    });
    invalid.push(GetAgentSecretRevisionRequest {
        revision: Some(Revision::Fixed(u64::MAX)),
        ..valid
    });
    for request in invalid {
        let response = client
            .get_agent_secret_revision(request)
            .await
            .unwrap()
            .into_inner();
        assert!(matches!(response.result,
            Some(ReadResult::Error(error)) if matches!(error.error, Some(Error::BadRequest(_)))));
    }
    join_set.abort_all();
}
