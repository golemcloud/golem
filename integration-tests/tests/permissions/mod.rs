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

mod audit;
mod management;

use crate::Tracing;
use golem_client::api::WorkerError;
use golem_client::api::{
    RegistryServiceClient, RegistryServiceClientLive, WorkerClient, WorkerClientLive,
};
use golem_client::model::StoredCard;
use golem_common::model::agent::{AgentTypeName, OwnedAgentId, ParsedAgentKey};
use golem_common::model::application::Application;
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::card::{
    CardParseError, PolymorphicPermissionPattern, parse_polymorphic_permission,
};
use golem_common::model::component::{ComponentDto, ComponentName};
use golem_common::model::environment::Environment;
use golem_common::model::filesystem::FileReadSource;
use golem_common::model::{AgentStatus, IdempotencyKey, PromiseId};
use golem_common::schema::{FromSchema, FromSchemaError, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_schema::model::{AgentId as SchemaAgentId, CardId as SchemaCardId};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::registry::share_permissions;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use uuid::Uuid;

inherit_test_dep!(Tracing);
inherit_test_dep!(EnvBasedTestDependencies);

const SUSPEND_TIMEOUT: Duration = Duration::from_secs(30);

fn card_id(card: &StoredCard) -> Uuid {
    match card {
        StoredCard::Concrete(card) => card.card_id,
        StoredCard::Polymorphic(card) => card.card_id,
    }
}

fn parent_ids(card: &StoredCard) -> &[Uuid] {
    match card {
        StoredCard::Concrete(card) => &card.parent_ids,
        StoredCard::Polymorphic(card) => &card.parent_ids,
    }
}

fn holds(wallet: &[StoredCard], card: Uuid) -> bool {
    wallet.iter().any(|stored| card_id(stored) == card)
}

/// The agents of the type `agent_type` of the component `component_name` in `env`.
fn agent_recipient(
    user: &TestUserContext<EnvBasedTestDependencies>,
    app: &Application,
    env: &Environment,
    component_name: &str,
    agent_type: &str,
) -> RecipientPattern {
    RecipientPattern::Agent {
        account: user.account_email.clone(),
        application: app.name.clone(),
        environment: env.name.clone(),
        component: ComponentName(component_name.to_string()),
        agent_type: AgentTypeName(agent_type.to_string()),
    }
}

/// The right to derive, inspect and revoke every card of `account`, and to install them on
/// `install_recipient`.
fn card_grants(
    account: &str,
    install_recipient: &RecipientPattern,
) -> anyhow::Result<Vec<PolymorphicPermissionPattern>> {
    Ok([
        format!("card({account}) @ * : derive : *"),
        format!("card({account}) @ * : inspect : *"),
        format!("card({account}) @ * : revoke : *"),
        format!(
            "card({account}) @ * : install : {}",
            install_recipient.render()
        ),
    ]
    .iter()
    .map(|grant| parse_polymorphic_permission(grant))
    .collect::<Result<Vec<_>, _>>()?)
}

/// Whether the wallet of `agent` holds the card `card`.
async fn has_card(
    user: &TestUserContext<EnvBasedTestDependencies>,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    card: SchemaCardId,
) -> anyhow::Result<bool> {
    user.invoke_and_await_agent(component, agent, "has_card", data_value!(card))
        .await?
        .into_typed::<bool>()
}

/// What `invoke_and_await_scope` observed of the scope card it derived for one invocation.
struct ScopeObservation {
    present: bool,
    parent_matches: bool,
    grants_match: bool,
    card: SchemaCardId,
}

impl FromSchema for ScopeObservation {
    fn from_value(value: &SchemaValue) -> Result<Self, FromSchemaError> {
        let (present, parent_matches, grants_match, card) = FromSchema::from_value(value)?;
        Ok(Self {
            present,
            parent_matches,
            grants_match,
            card,
        })
    }
}

/// The parent card that `derive_and_install_chain` derived and its child, which it installed in
/// the target's wallet.
struct DerivedChain {
    parent: SchemaCardId,
    child: SchemaCardId,
}

impl FromSchema for DerivedChain {
    fn from_value(value: &SchemaValue) -> Result<Self, FromSchemaError> {
        let (parent, child) = FromSchema::from_value(value)?;
        Ok(Self { parent, child })
    }
}

/// One named check of a guest scenario and its outcome.
#[derive(Debug)]
struct ScenarioCheck {
    name: String,
    passed: bool,
}

impl FromSchema for ScenarioCheck {
    fn from_value(value: &SchemaValue) -> Result<Self, FromSchemaError> {
        let (name, passed) = FromSchema::from_value(value)?;
        Ok(Self { name, passed })
    }
}

fn failed_checks(checks: &[ScenarioCheck]) -> Vec<&str> {
    checks
        .iter()
        .filter(|check| !check.passed)
        .map(|check| check.name.as_str())
        .collect()
}

/// Three started `ScopeCardAgent`s of a component that may derive, inspect, revoke and install
/// cards: a caller, a caller whose transfer is replayed, and a target.
struct ScopeCardAgents {
    user: TestUserContext<EnvBasedTestDependencies>,
    component: ComponentDto,
    registry_client: RegistryServiceClientLive,
    worker_client: WorkerClientLive,
    caller: ParsedAgentKey,
    replay_caller: ParsedAgentKey,
    target: ParsedAgentKey,
    caller_worker: OwnedAgentId,
    replay_caller_worker: OwnedAgentId,
    target_worker: OwnedAgentId,
}

impl ScopeCardAgents {
    async fn start(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let user = deps.user().await?;
        let (app, env) = user.app_and_env().await?;
        let component_name = "permissions-e2e";
        let install_target = agent_recipient(&user, &app, &env, component_name, "ScopeCardAgent");
        let grants = card_grants(user.account_email.as_str(), &install_target)?;
        let component = user
            .component(&env.id, "golem_it_host_api_tests_release")
            .name(component_name)
            .grant("ScopeCardAgent", grants)
            .store()
            .await?;
        let caller = agent_key!("ScopeCardAgent", "permissions-caller");
        let replay_caller = agent_key!("ScopeCardAgent", "permissions-replay-caller");
        let target = agent_key!("ScopeCardAgent", "permissions-target");
        let caller_worker = user.start_agent(&component.id, caller.clone()).await?;
        let replay_caller_worker = user
            .start_agent(&component.id, replay_caller.clone())
            .await?;
        let target_worker = user.start_agent(&component.id, target.clone()).await?;
        let registry_client = user.registry_service_client().await;
        let worker_client = user
            .deps
            .worker_service()
            .worker_http_client(&user.token)
            .await;
        Ok(Self {
            user,
            component,
            registry_client,
            worker_client,
            caller,
            replay_caller,
            target,
            caller_worker,
            replay_caller_worker,
            target_worker,
        })
    }

    async fn wallet(&self, worker: &OwnedAgentId) -> anyhow::Result<Vec<StoredCard>> {
        Ok(self
            .worker_client
            .get_agent_wallet(&worker.environment_id.0, &worker.agent_id.0, None)
            .await?)
    }

    async fn target_has_card(&self, card: SchemaCardId) -> anyhow::Result<bool> {
        has_card(&self.user, &self.component, &self.target, card).await
    }

    /// The deployed initial card is in the caller's wallet before guest code runs, and the
    /// registry stores it. Returns its ID.
    async fn check_initial_card(&self) -> anyhow::Result<Uuid> {
        let initial_card_id = self
            .component
            .metadata
            .agent_type_provision_configs
            .get(&AgentTypeName("ScopeCardAgent".to_string()))
            .expect("ScopeCardAgent initial card is missing")
            .initial_permissions
            .card_id
            .0;
        assert!(
            holds(&self.wallet(&self.caller_worker).await?, initial_card_id),
            "the deployed initial card must be installed before guest code runs"
        );
        let stored_initial = self.registry_client.get_card(&initial_card_id).await?;
        assert_eq!(card_id(&stored_initial), initial_card_id);
        Ok(initial_card_id)
    }

    async fn check_scope_card_ends_with_invocation(&self) -> anyhow::Result<()> {
        let scope = self
            .user
            .invoke_and_await_agent(
                &self.component,
                &self.caller,
                "invoke_and_await_scope",
                data_value!("permissions-target"),
            )
            .await?
            .into_typed::<ScopeObservation>()?;
        assert_eq!(
            (scope.present, scope.parent_matches, scope.grants_match),
            (true, true, true)
        );
        assert!(
            !self.target_has_card(scope.card).await?,
            "the exact scope card must not survive invocation end"
        );
        Ok(())
    }

    /// Derives a parent from the initial card and a child from it, and transfers the child to
    /// the target.
    async fn derive_and_transfer_chain(
        &self,
        initial_card_id: Uuid,
    ) -> anyhow::Result<DerivedChain> {
        let chain = self
            .user
            .invoke_and_await_agent(
                &self.component,
                &self.caller,
                "derive_and_install_chain",
                data_value!(
                    SchemaAgentId::from(self.caller_worker.agent_id.0),
                    SchemaAgentId::from(self.target_worker.agent_id.0)
                ),
            )
            .await?
            .into_typed::<DerivedChain>()?;
        let stored_parent = self.registry_client.get_card(&chain.parent.uuid).await?;
        let stored_child = self.registry_client.get_card(&chain.child.uuid).await?;
        assert_eq!(parent_ids(&stored_parent), &[initial_card_id]);
        assert_eq!(parent_ids(&stored_child), &[chain.parent.uuid]);
        assert!(
            self.target_has_card(chain.child.clone()).await?,
            "the transferred child must be installed in the target wallet"
        );
        Ok(chain)
    }

    /// Suspends a derive-and-transfer on a promise, crashes the caller, completes the promise,
    /// and returns the card that the replayed transfer installed.
    async fn replay_transfer_after_crash(&self) -> anyhow::Result<SchemaCardId> {
        let user = &self.user;
        let release = user
            .invoke_and_await_agent(
                &self.component,
                &self.replay_caller,
                "create_release_promise",
                data_value!(),
            )
            .await?
            .into_typed::<PromiseId>()?;
        let replay_key = IdempotencyKey::fresh();
        let replay_params = data_value!(
            SchemaAgentId::from(self.target_worker.agent_id.0),
            release.clone()
        );
        user.invoke_agent_with_key(
            &self.component,
            &self.replay_caller,
            &replay_key,
            "derive_and_install_after_promise",
            replay_params.clone(),
        )
        .await?;
        user.wait_for_status(
            &self.replay_caller_worker,
            AgentStatus::Suspended,
            SUSPEND_TIMEOUT,
        )
        .await?;
        user.simulated_crash(&self.replay_caller_worker).await?;
        user.complete_promise(&self.replay_caller_worker.environment_id, &release, vec![1])
            .await?;
        let replay_card_id = user
            .invoke_and_await_agent_with_key(
                &self.component,
                &self.replay_caller,
                &replay_key,
                "derive_and_install_after_promise",
                replay_params,
            )
            .await?
            .into_typed::<SchemaCardId>()?;
        assert_eq!(
            card_id(&self.registry_client.get_card(&replay_card_id.uuid).await?),
            replay_card_id.uuid
        );
        assert!(
            self.target_has_card(replay_card_id.clone()).await?,
            "the replayed transfer must install exactly the derived card"
        );
        Ok(replay_card_id)
    }

    /// Revoking the parent removes it and its child, and leaves the replayed transfer installed.
    async fn revoke_chain(
        &self,
        chain: DerivedChain,
        replay_card_id: SchemaCardId,
    ) -> anyhow::Result<()> {
        let revoked = self
            .user
            .invoke_and_await_agent(
                &self.component,
                &self.caller,
                "revoke_card_by_id",
                data_value!(chain.parent.clone()),
            )
            .await?
            .into_typed::<u32>()?;
        assert_eq!(revoked, 2, "revocation must cut the parent and child");
        assert!(
            !self.target_has_card(chain.child.clone()).await?,
            "the revoked child must be removed at the target's next boundary"
        );

        let caller_wallet = self.wallet(&self.caller_worker).await?;
        let target_wallet = self.wallet(&self.target_worker).await?;
        assert!(!holds(&caller_wallet, chain.parent.uuid));
        assert!(!holds(&target_wallet, chain.child.uuid));
        assert!(
            holds(&target_wallet, replay_card_id.uuid),
            "the unrelated replayed transfer must remain installed"
        );
        Ok(())
    }
}

#[test]
#[timeout("8m")]
#[tracing::instrument]
async fn permission_cards_work_across_services_and_replay(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let agents = ScopeCardAgents::start(deps).await?;
    let initial_card_id = agents.check_initial_card().await?;
    agents.check_scope_card_ends_with_invocation().await?;
    let chain = agents.derive_and_transfer_chain(initial_card_id).await?;
    let replay_card_id = agents.replay_transfer_after_crash().await?;
    agents.revoke_chain(chain, replay_card_id).await
}

#[test]
#[timeout("8m")]
#[tracing::instrument]
async fn typed_permission_card_api_runs_the_shared_scenario(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (app, env) = user.app_and_env().await?;
    let component_name = "permissions-typed-scenario";
    let grants = card_grants(
        user.account_email.as_str(),
        &agent_recipient(&user, &app, &env, component_name, "ScopeCardAgent"),
    )?;
    let component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name(component_name)
        .grant("ScopeCardAgent", grants)
        .store()
        .await?;
    let caller = agent_key!("ScopeCardAgent", "typed-scenario-caller");
    let target_name = "typed-scenario-target";
    let target = agent_key!("ScopeCardAgent", target_name);
    let caller_worker = user.start_agent(&component.id, caller.clone()).await?;
    let target_worker = user.start_agent(&component.id, target.clone()).await?;

    let checks = user
        .invoke_and_await_agent(
            &component,
            &caller,
            "typed_card_scenario",
            data_value!(
                SchemaAgentId::from(caller_worker.agent_id.0),
                SchemaAgentId::from(target_worker.agent_id.0),
                target_name,
                agent_recipient(&user, &app, &env, component_name, "EphemeralScopeCardAgent")
                    .render()
            ),
        )
        .await?
        .into_typed::<Vec<ScenarioCheck>>()?;
    let failed = failed_checks(&checks);
    assert_eq!(checks.len(), 14, "unexpected scenario checks: {checks:?}");
    assert!(failed.is_empty(), "failed scenario checks: {failed:?}");

    let kept = user
        .invoke_and_await_agent(
            &component,
            &caller,
            "keep_scope_card",
            data_value!(target_name),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(
        kept,
        "the kept scope card must work during its own invocation"
    );
    let stale_checks = user
        .invoke_and_await_agent(
            &component,
            &caller,
            "stale_scope_card_observations",
            data_value!(target_name),
        )
        .await?
        .into_typed::<Vec<ScenarioCheck>>()?;
    let failed = failed_checks(&stale_checks);
    assert_eq!(
        stale_checks.len(),
        9,
        "unexpected stale scope-card checks: {stale_checks:?}"
    );
    assert!(
        failed.is_empty(),
        "failed stale scope-card checks: {failed:?}"
    );

    let error = user
        .invoke_and_await_agent(&component, &caller, "use_moved_card", data_value!())
        .await
        .expect_err("using a moved card must fail the invocation");
    assert!(
        format!("{error:#}").contains("already been moved"),
        "unexpected moved-card failure: {error:#}"
    );

    Ok(())
}

#[test]
#[timeout("8m")]
#[tracing::instrument]
async fn filesystem_permissions_enforce_recipient_isolation_across_recovery(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (app, env) = user.app_and_env().await?;
    let component_name = "permissions-filesystem";
    let filesystem_recipient = agent_recipient(&user, &app, &env, component_name, "FileSystem");
    let other_recipient = agent_recipient(&user, &app, &env, component_name, "Environment");
    let component = user
        .component(&env.id, "golem_it_host_api_tests_release")
        .name(component_name)
        .without_default_host_permissions("FileSystem")
        .try_update_agent_provision_config("FileSystem", |config| {
            config.initial_permissions.lower_bound.positive.clear();
            for grant in [
                format!(
                    "env(?agent) @ {} : read : GOLEM_AGENT_ID",
                    filesystem_recipient.render()
                ),
                format!(
                    "filesystem(?agent) @ {} : write : /allowed.txt",
                    filesystem_recipient.render()
                ),
                format!(
                    "filesystem(?agent) @ {} : read : /allowed.txt",
                    filesystem_recipient.render()
                ),
                format!(
                    "filesystem(?agent) @ {} : write : /wrong-recipient.txt",
                    other_recipient.render()
                ),
            ] {
                config
                    .initial_permissions
                    .lower_bound
                    .positive
                    .push(parse_polymorphic_permission(&grant)?);
            }
            Ok::<_, CardParseError>(())
        })?
        .store()
        .await?;
    let agent = agent_key!("FileSystem", "host-permission-recovery");
    let worker = user.start_agent(&component.id, agent.clone()).await?;

    let allowed = user
        .invoke_and_await_agent(
            &component,
            &agent,
            "write_file",
            data_value!("/allowed.txt", "persisted"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(allowed, Ok(()));

    let denied = user
        .invoke_and_await_agent(
            &component,
            &agent,
            "write_file",
            data_value!("/wrong-recipient.txt", "must not exist"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        denied
            .expect_err("a grant addressed to another agent type must be filtered out")
            .to_ascii_lowercase()
            .contains("not permitted"),
        "filesystem policy denial must be returned as a typed guest error"
    );
    assert!(
        user.get_file_contents(&worker, "/wrong-recipient.txt")
            .await
            .is_err(),
        "a denied write must not create its target"
    );

    user.interrupt(&worker).await?;
    user.resume(&worker, false).await?;
    user.simulated_crash(&worker).await?;
    let recovered = user
        .invoke_and_await_agent(&component, &agent, "read_file", data_value!("/allowed.txt"))
        .await?
        .into_typed::<Result<String, String>>()?;
    assert_eq!(recovered, Ok("persisted".to_string()));

    let denied_after_recovery = user
        .invoke_and_await_agent(
            &component,
            &agent,
            "write_file",
            data_value!("/wrong-recipient.txt", "still denied"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(denied_after_recovery.is_err());

    Ok(())
}

/// Whether `error` is the answer of an unknown agent: the answer of a denied agent read.
fn is_unknown_agent(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<golem_client::Error<WorkerError>>(),
        Some(golem_client::Error::Item(WorkerError::Error404(_)))
    )
}

#[test]
#[timeout("8m")]
#[tracing::instrument]
async fn file_reads_and_listings_need_a_filesystem_permission_for_the_path(
    deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let owner = deps.user().await?;
    let viewer = deps.user().await?;
    let reader = deps.user().await?;
    let (app, env) = owner.app_and_env().await?;
    let component = owner
        .component(&env.id, "golem_it_host_api_tests_release")
        .name("permissions-file-reads")
        .store()
        .await?;
    let agent = agent_key!("FileSystem", "file-reads");
    let worker = owner.start_agent(&component.id, agent.clone()).await?;
    let created = owner
        .invoke_and_await_agent(&component, &agent, "create_directory", data_value!("/logs"))
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(created, Ok(()));
    for (path, contents) in [("/logs/a.txt", "log"), ("/secret.txt", "secret")] {
        let written = owner
            .invoke_and_await_agent(
                &component,
                &agent,
                "write_file",
                data_value!(path, contents),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert_eq!(written, Ok(()));
    }
    let agent_path = format!(
        "{}/{}/{}/{}/{}",
        owner.account_email.as_str(),
        app.name.0,
        env.name.0,
        component.component_name.0,
        worker.agent_id
    );
    let view_and_oplog = |grantee: &TestUserContext<EnvBasedTestDependencies>| {
        let grantee = grantee.account_email.as_str();
        vec![
            format!("agent({agent_path}) @ {grantee} : view : *"),
            format!("oplog({agent_path}) @ {grantee} : read : *"),
        ]
    };
    share_permissions(&owner, &viewer, "view-and-oplog", view_and_oplog(&viewer)).await?;
    let mut logs = view_and_oplog(&reader);
    logs.push(format!(
        "filesystem({agent_path}) @ {} : read : /logs/**",
        reader.account_email.as_str()
    ));
    for verb in ["stat", "list"] {
        logs.push(format!(
            "filesystem({agent_path}) @ {} : {verb} : /logs/**",
            reader.account_email.as_str()
        ));
    }
    share_permissions(&owner, &reader, "view-oplog-and-logs", logs).await?;

    // No filesystem grant reads no file.
    let denied = viewer
        .get_file_contents(&worker, "/logs/a.txt")
        .await
        .expect_err("a share without a filesystem grant must not read a file");
    assert!(is_unknown_agent(&denied), "{denied:#}");

    // A filesystem grant reads only the paths that it names.
    assert_eq!(
        reader.get_file_contents(&worker, "/logs/a.txt").await?,
        "log".as_bytes()
    );
    let outside = reader
        .get_file_contents(&worker, "/secret.txt")
        .await
        .expect_err("a filesystem grant must not read a path outside its pattern");
    assert!(is_unknown_agent(&outside), "{outside:#}");

    // No filesystem grant lists no directory.
    let denied = viewer
        .get_file_system_node(&worker, "/logs")
        .await
        .expect_err("a share without a filesystem grant must not list a directory");
    assert!(is_unknown_agent(&denied), "{denied:#}");

    // A filesystem grant lists only the directories that it names.
    let (source, listed) = reader.list_files(&worker, "/logs", false).await?;
    assert_eq!(
        (
            source,
            listed
                .iter()
                .map(|node| node.name.as_str())
                .collect::<Vec<_>>()
        ),
        (FileReadSource::Live, vec!["a.txt"])
    );
    let outside = reader
        .get_file_system_node(&worker, "/")
        .await
        .expect_err("a filesystem grant must not list a directory outside its pattern");
    assert!(is_unknown_agent(&outside), "{outside:#}");

    Ok(())
}
