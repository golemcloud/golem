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

//! The limit on the path segments of a filesystem grant in a new permission card, on the
//! component update and the deployment that make a card. A card that was stored before the limit
//! still reads over REST.

use crate::api::make_open_api_service;
use crate::bootstrap::Services;
use crate::config::{ComponentCompilationConfig, LoginConfig, RegistryServiceConfig};
use crate::repo::card::{CardRepo, DbCardRepo};
use crate::repo::component::{ComponentRepo, DbComponentRepo};
use crate::repo::model::audit::DeletableRevisionAuditFields;
use crate::repo::model::card::CardRecord;
use crate::repo::model::component::ComponentRevisionRecord;
use crate::repo::model::hash::SqlBlake3Hash;
use crate::services::component::ComponentError;
use crate::services::deployment::{DeployValidationError, DeploymentWriteError};
use golem_common::model::agent::{AgentMode, AgentTypeName, Snapshotting};
use golem_common::model::application::{ApplicationCreation, ApplicationName};
use golem_common::model::card::{
    CardManagedBy, CardManagedByAgentInitial, DelegationCard, DelegationSurface, StoredCard,
    parse_polymorphic_permission, permission_card_envelope,
};
use golem_common::model::component::{
    AgentTypeInitialPermissions, AgentTypeProvisionConfigUpdate, ComponentId, ComponentRevision,
    ComponentUpdate,
};
use golem_common::model::component_metadata::{
    AgentTypeProvisionConfig, ComponentMetadata, KnownExports,
};
use golem_common::model::deployment::{DeploymentCreation, DeploymentVersion};
use golem_common::model::diff::Hashable;
use golem_common::model::environment::{EnvironmentCreation, EnvironmentId, EnvironmentName};
use golem_common::model::tool::{
    ToolDeclarationConfig, ToolDeploymentMetadata, ToolName, ToolProvisionConfig,
};
use golem_common::schema::agent::{
    AgentConstructorSchema, AgentTypeKind, AgentTypeSchema, InputSchema,
};
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::tool::{CommandNode, CommandTree, Doc, Globals, Tool};
use golem_schema::Empty;
use golem_service_base::config::BlobStorageConfig;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::repo::Blob;
use golem_service_support::config::{DbConfig, DbSqliteConfig};
use poem::test::TestClient;
use std::collections::BTreeMap;
use test_r::{test, timeout};
use tokio::task::JoinSet;
use uuid::Uuid;

const TOO_LONG: &str = "the path pattern has 257 segments; a permission card allows at most 256";

/// A Wasm component with no content. An update that changes the agent types analyses a binary,
/// and the agent types of this update come from the update itself.
const EMPTY_COMPONENT: &[u8] = b"\0asm\r\0\x01\0";

fn path_of(segment: &str, segments: usize) -> String {
    format!("/{segment}").repeat(segments)
}

/// Initial permissions with one grant: the read of the file at `path`.
fn read_grant(path: &str) -> AgentTypeInitialPermissions {
    let grant =
        parse_polymorphic_permission(&format!("filesystem(?agent) @ * : read : {path}")).unwrap();
    AgentTypeInitialPermissions::from_patterns(vec![grant], Vec::new(), Vec::new(), Vec::new())
}

fn agent_type(name: &AgentTypeName) -> AgentTypeSchema {
    AgentTypeSchema {
        kind: AgentTypeKind::Regular,
        type_name: name.clone(),
        description: String::new(),
        source_language: String::new(),
        serial: true,
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters([]),
        },
        methods: vec![],
        dependencies: vec![],
        mode: AgentMode::Durable,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: None,
    }
}

fn provision_config(initial_permissions: &AgentTypeInitialPermissions) -> AgentTypeProvisionConfig {
    AgentTypeProvisionConfig {
        initial_permissions: initial_permissions.to_polymorphic_card(),
        env: BTreeMap::new(),
        config: vec![],
        plugins: vec![],
        files: vec![],
    }
}

/// The metadata of a component with one tool, `zeta`, that grants `initial_permissions`.
fn tool_metadata(initial_permissions: AgentTypeInitialPermissions) -> ComponentMetadata {
    let tool = Tool {
        version: "1.0.0".to_string(),
        requires_filesystem: false,
        http_mount: None,
        commands: CommandTree {
            nodes: vec![CommandNode {
                name: "zeta".to_string(),
                aliases: Vec::new(),
                doc: Doc::default(),
                http: None,
                globals: Globals::default(),
                subcommands: Vec::new(),
                body: None,
            }],
        },
        schema: SchemaGraph::empty(),
    };
    ComponentMetadata::from_parts_with_tools(
        KnownExports {
            tool_guest_interface: Some("golem:tool/guest@0.1.0".to_string()),
            ..KnownExports::default()
        },
        Vec::new(),
        Vec::new(),
        BTreeMap::new(),
        BTreeMap::from([(
            ToolName::try_from("zeta".to_string()).unwrap(),
            ToolDeploymentMetadata {
                definition: tool,
                configuration: ToolDeclarationConfig {
                    tools: Default::default(),
                    provision: ToolProvisionConfig::default(),
                    binding: Default::default(),
                    initial_permissions,
                },
                components: Default::default(),
                agents: Default::default(),
            },
        )]),
    )
}

/// An update of the initial permissions of one agent type.
fn initial_permissions_update(
    current_revision: ComponentRevision,
    agent_types: Option<Vec<AgentTypeSchema>>,
    agent_type: &AgentTypeName,
    initial_permissions: AgentTypeInitialPermissions,
) -> ComponentUpdate {
    ComponentUpdate {
        package_metadata: None,
        current_revision,
        component_provision_config: None,
        agent_types,
        oplog_processor_config: None,
        agent_type_provision_config_updates: Some(BTreeMap::from([(
            agent_type.clone(),
            AgentTypeProvisionConfigUpdate {
                initial_permissions: Some(initial_permissions),
                ..Default::default()
            },
        )])),
        tools: None,
        tool_deployment_config_updates: None,
        tool_middlewares: None,
        tool_middleware_provision_config_updates: None,
        allow_incompatible_config: false,
    }
}

/// A registry on SQLite in a temporary folder, with one application of the root account.
struct Registry {
    services: Services,
    config: RegistryServiceConfig,
    db: DbSqliteConfig,
    _tasks: JoinSet<anyhow::Result<()>>,
    _directory: tempfile::TempDir,
}

impl Registry {
    async fn start() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let db = DbSqliteConfig {
            database: directory
                .path()
                .join("registry.db")
                .to_string_lossy()
                .into(),
            max_connections: 4,
            foreign_keys: true,
        };
        let config = RegistryServiceConfig {
            db: DbConfig::Sqlite(db.clone()),
            login: LoginConfig::Disabled(Empty {}),
            blob_storage: BlobStorageConfig::default_in_memory(),
            component_compilation: ComponentCompilationConfig::Disabled(Empty {}),
            ..Default::default()
        };
        let mut tasks = JoinSet::new();
        let services = Services::new_without_component_builtins(&config, &mut tasks)
            .await
            .unwrap();
        Self {
            services,
            config,
            db,
            _tasks: tasks,
            _directory: directory,
        }
    }

    async fn environments(&self, names: &[&str]) -> Vec<EnvironmentId> {
        let root = &self.config.initial_accounts["root"];
        let application = self
            .services
            .application_service
            .create(
                root.id,
                ApplicationCreation {
                    name: ApplicationName("card-path-limit".into()),
                },
                &AuthCtx::System,
            )
            .await
            .unwrap();
        let mut environments = Vec::new();
        for name in names {
            let environment = self
                .services
                .environment_service
                .create(
                    application.id,
                    EnvironmentCreation {
                        name: EnvironmentName((*name).into()),
                        compatibility_check: false,
                        tool_compatibility_mode: Default::default(),
                        version_check: false,
                        security_overrides: false,
                    },
                    &AuthCtx::System,
                )
                .await
                .unwrap();
            environments.push(environment.id);
        }
        environments
    }

    /// Stores a component revision and its cards straight through the repository, as an earlier
    /// registry stored them.
    async fn store_component(
        &self,
        pool: &SqlitePool,
        environment: EnvironmentId,
        component_id: ComponentId,
        metadata: ComponentMetadata,
        cards: Vec<CardRecord>,
    ) {
        let owner = self.config.initial_accounts["root"].id;
        DbComponentRepo::logged(pool.clone())
            .create(
                environment.0,
                "shop:cart",
                ComponentRevisionRecord {
                    component_id: component_id.0,
                    revision_id: 0,
                    hash: SqlBlake3Hash::empty(),
                    audit: DeletableRevisionAuditFields::new(owner.0),
                    size: 0.into(),
                    metadata: Blob::new(metadata),
                    object_store_key: String::new(),
                    binary_hash: SqlBlake3Hash::empty(),
                    package_metadata: None,
                },
                cards,
            )
            .await
            .unwrap();
    }

    /// The root account, with one stored card as its delegation: the read of every file.
    async fn deployer(&self, pool: &SqlitePool) -> AuthCtx {
        let parent = read_grant("/**").to_polymorphic_card();
        let parent_id = parent.card_id;
        let envelope = permission_card_envelope(&parent.lower_positive, &[], &[], &[]).unwrap();
        DbCardRepo::new(pool.clone())
            .create(CardRecord::polymorphic_creation(parent, None))
            .await
            .unwrap();
        let token = self.config.initial_accounts["root"].token.clone().unwrap();
        let AuthCtx::User(mut user) = self
            .services
            .auth_service
            .authenticate_token(token)
            .await
            .unwrap()
        else {
            unreachable!()
        };
        user.delegation_surface = Some(DelegationSurface {
            cards: vec![DelegationCard {
                source_card_id: Some(parent_id),
                lower_positive: envelope.lower_positive,
                lower_negative: vec![],
                upper_positive: vec![],
                upper_negative: vec![],
            }],
        });
        AuthCtx::User(user)
    }

    async fn deploy(
        &self,
        environment: EnvironmentId,
        auth: &AuthCtx,
    ) -> Result<(), DeploymentWriteError> {
        let plan = self
            .services
            .deployment_service
            .get_current_deployment_plan(environment, &AuthCtx::System)
            .await
            .unwrap();
        self.services
            .deployment_write_service
            .create_deployment(
                environment,
                DeploymentCreation {
                    current_revision: plan.current_revision,
                    expected_deployment_hash: plan.to_diffable().hash().unwrap(),
                    version: DeploymentVersion("0.0.1".into()),
                    agent_secret_defaults: vec![],
                    quota_resource_defaults: vec![],
                    retry_policy_defaults: vec![],
                    publish_tools: vec![],
                    remote_tools: vec![],
                    mcp_imports: vec![],
                    publish_tool_middlewares: vec![],
                    remote_tool_middlewares: vec![],
                    universal_tool_middlewares: vec![],
                    environment_tool_middleware_bindings: Default::default(),
                    agent_tool_middleware_bindings: Default::default(),
                    replace_incompatible_agent_secrets: false,
                },
                auth,
            )
            .await
            .map(|_| ())
    }
}

/// A component update makes a new initial card for an agent type in two ways: for an agent type
/// with a provision config, and for an agent type that the update adds. Each way refuses a path
/// of 257 segments and accepts a path of 256 segments.
#[test]
#[timeout("120s")]
async fn component_updates_refuse_a_path_longer_than_a_permission_card_allows() {
    let registry = Registry::start().await;
    let environments = registry.environments(&["test"]).await;
    let cart = AgentTypeName("Cart".into());
    let basket = AgentTypeName("Basket".into());
    let component_id = ComponentId(Uuid::new_v4());
    let pool = SqlitePool::configured(&registry.db).await.unwrap();
    registry
        .store_component(
            &pool,
            environments[0],
            component_id,
            ComponentMetadata::from_parts(
                KnownExports::default(),
                vec![],
                vec![agent_type(&cart)],
                BTreeMap::from([(
                    cart.clone(),
                    provision_config(&AgentTypeInitialPermissions::default()),
                )]),
            ),
            vec![],
        )
        .await;
    let deployer = registry.deployer(&pool).await;
    pool.close().await;

    let mut revision = ComponentRevision::INITIAL;
    for (agent_types, updated, segment) in [
        (None, &cart, "a"),
        (
            Some(vec![agent_type(&cart), agent_type(&basket)]),
            &basket,
            "b",
        ),
    ] {
        let wasm = agent_types.as_ref().map(|_| EMPTY_COMPONENT.to_vec());
        let refused = registry
            .services
            .component_write_service
            .update(
                component_id,
                initial_permissions_update(
                    revision,
                    agent_types.clone(),
                    updated,
                    read_grant(&path_of(segment, 257)),
                ),
                wasm.clone(),
                None,
                &deployer,
            )
            .await;
        assert!(
            matches!(
                &refused,
                Err(ComponentError::InvalidAgentInitialPermissionCard { agent_type, message })
                    if agent_type == updated && message.contains(TOO_LONG)
            ),
            "{updated}: {refused:?}"
        );

        let longest = read_grant(&path_of(segment, 256));
        let accepted = registry
            .services
            .component_write_service
            .update(
                component_id,
                initial_permissions_update(revision, agent_types, updated, longest.clone()),
                wasm,
                None,
                &deployer,
            )
            .await
            .unwrap();
        assert_eq!(
            accepted.metadata.agent_type_provision_configs()[updated]
                .initial_permissions
                .lower_positive,
            longest.lower_bound.positive,
            "{updated}"
        );
        revision = accepted.revision;
    }
}

/// A deployment makes the initial card of each tool that grants initial permissions. It refuses
/// a tool card with a path of 257 segments and accepts one with 256 segments.
#[test]
#[timeout("120s")]
async fn tool_cards_refuse_a_path_longer_than_a_permission_card_allows() {
    let registry = Registry::start().await;
    let environments = registry.environments(&["too-long", "longest"]).await;
    let pool = SqlitePool::configured(&registry.db).await.unwrap();
    for (environment, segments) in environments.iter().zip([257, 256]) {
        registry
            .store_component(
                &pool,
                *environment,
                ComponentId(Uuid::new_v4()),
                tool_metadata(read_grant(&path_of("a", segments))),
                vec![],
            )
            .await;
    }
    let deployer = registry.deployer(&pool).await;
    pool.close().await;

    let refused = registry.deploy(environments[0], &deployer).await;
    assert!(
        matches!(
            &refused,
            Err(DeploymentWriteError::DeploymentValidationFailed(errors))
                if errors.iter().any(|error| matches!(
                    error,
                    DeployValidationError::InvalidToolInitialPermissions { reason, .. }
                        if reason.contains(TOO_LONG)
                ))
        ),
        "{refused:?}"
    );
    registry.deploy(environments[1], &deployer).await.unwrap();
}

/// The initial card of an agent type that an earlier registry stored with a path of 300 segments
/// reads over REST as it was stored.
#[test]
#[timeout("120s")]
async fn a_stored_card_with_a_longer_path_reads_over_rest() {
    let registry = Registry::start().await;
    let environments = registry.environments(&["test"]).await;
    let cart = AgentTypeName("Cart".into());
    let component_id = ComponentId(Uuid::new_v4());
    let permissions = read_grant(&path_of("a", 300));
    let config = provision_config(&permissions);
    let card = config.initial_permissions.clone();
    let pool = SqlitePool::configured(&registry.db).await.unwrap();
    registry
        .store_component(
            &pool,
            environments[0],
            component_id,
            ComponentMetadata::from_parts(
                KnownExports::default(),
                vec![],
                vec![agent_type(&cart)],
                BTreeMap::from([(cart.clone(), config)]),
            ),
            vec![CardRecord::polymorphic_creation(
                card.clone(),
                Some(CardManagedBy::AgentInitial(CardManagedByAgentInitial {
                    component_id,
                    component_revision: ComponentRevision::INITIAL,
                    agent_type: cart,
                })),
            )],
        )
        .await;
    pool.close().await;

    let api = TestClient::new(make_open_api_service(&registry.services));
    let token = registry.config.initial_accounts["root"]
        .token
        .as_ref()
        .unwrap()
        .secret();
    let response = api
        .get(format!("/v1/cards/{}", card.card_id))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await;
    response.assert_status_is_ok();
    let stored: StoredCard = response.0.into_body().into_json().await.unwrap();

    let StoredCard::Polymorphic(stored) = stored else {
        panic!("the initial card of an agent type is polymorphic: {stored:?}")
    };
    assert_eq!(stored.card_id, card.card_id);
    assert_eq!(stored.lower_positive, permissions.lower_bound.positive);
}
