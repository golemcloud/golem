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

//! A tool invocation on an agent can name the incarnation of the agent and the deployment
//! revision that it must run on, and can refuse a tool that provisions files.

use crate::api::tool_env_overlay::{
    EnvOverlayObservation, HostedProbe, OBSERVE, OWNER_TERM, PROBE, empty_input,
    public_empty_input, rest_observation,
};
use golem_client::ErrorInfo;
use golem_client::api::{AgentClient, RegistryServiceClient};
use golem_client::model::{NativeToolInvocationMode, NativeToolInvocationRequest};
use golem_common::base_model::api::error_code;
use golem_common::base_model::deployment::DeploymentRetryPolicyDefault;
use golem_common::base_model::retry_policy::{
    ApiNeverPolicy, ApiPredicate, ApiPredicateFalse, ApiRetryPolicy,
};
use golem_common::model::agent::{AgentTypeName, OwnedAgentId};
use golem_common::model::component::{
    AgentFileOptions, AgentFilePath, AgentFilePermissions, ArchiveFilePath, CanonicalFilePath,
    ComponentUpdate, ToolDeploymentConfigUpdate, ToolProvisionConfigUpdate,
};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::invocation_session_public::{
    INVOCATION_SESSION_VERSION, PublicClientMessage, PublicErrorCode, PublicNativeToolTarget,
    PublicServerMessage,
};
use golem_common::model::json::NormalizedJsonValue;
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::tool::ToolBindingInput;
use golem_common::model::tool_middleware::ToolMiddlewareInstallation;
use golem_common::model::{AgentFingerprint, IdempotencyKey};
use golem_common::schema::ExternalTypedSchemaValue;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, build_ifs_archive, component_update};
use golem_test_framework::model::IFSEntry;
use golem_test_framework::oplog::OplogView;
use integration_tests::api_error::assert_api_error;
use integration_tests::public_session::PublicInvocationSocket;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::path::PathBuf;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(EnvBasedTestDependencies);

/// The probe's agent after it was deleted and started again with the same ID.
struct Recreated {
    probe: HostedProbe,
    agent: OwnedAgentId,
    stale: AgentFingerprint,
    current: AgentFingerprint,
}

impl Recreated {
    async fn deploy(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let probe = HostedProbe::deploy(deps).await?;
        let agent = OwnedAgentId::new(probe.env.id, &probe.agent);
        let stale = probe.user.get_worker_metadata(&agent).await?.fingerprint;
        probe.user.delete_worker(&agent).await?;
        let recreated = HostedProbe::start_agent(&probe.user, &probe.caller).await?;
        assert_eq!(
            recreated, probe.agent,
            "the recreated agent has the same ID"
        );
        let current = probe.user.get_worker_metadata(&agent).await?.fingerprint;
        assert_ne!(current, stale, "the recreated agent is a new incarnation");
        Ok(Self {
            probe,
            agent,
            stale,
            current,
        })
    }

    fn rest_request(
        &self,
        expected_fingerprint: AgentFingerprint,
    ) -> anyhow::Result<NativeToolInvocationRequest> {
        Ok(NativeToolInvocationRequest {
            agent_id: Some(self.probe.agent.as_uuid()),
            component_id: None,
            tool_name: PROBE.to_string(),
            command_path: vec![OBSERVE.to_string()],
            input: Some(
                ExternalTypedSchemaValue::try_from(empty_input()?).map_err(anyhow::Error::msg)?,
            ),
            mode: NativeToolInvocationMode::Await,
            schedule_at: None,
            expected_fingerprint: Some(expected_fingerprint.0),
            expected_deployment_revision: None,
            refuse_provisioned_files: None,
            env_overlay: None,
        })
    }

    fn session_start(
        &self,
        expected_fingerprint: AgentFingerprint,
    ) -> anyhow::Result<PublicClientMessage> {
        Ok(PublicClientMessage::ToolStart {
            attempt_id: uuid::Uuid::new_v4(),
            application: self.probe.app.name.to_string(),
            environment: self.probe.env.name.to_string(),
            idempotency_key: IdempotencyKey::fresh().value,
            tool_name: PROBE.to_string(),
            command_path: vec![OBSERVE.to_string()],
            target: PublicNativeToolTarget::Agent {
                agent_id: self.probe.agent,
                expected_fingerprint: Some(expected_fingerprint),
            },
            input: Box::new(public_empty_input()?),
            stdin: false,
            stdout: false,
            stderr: false,
            env_overlay: Default::default(),
            expected_deployment_revision: None,
            refuse_provisioned_files: false,
            version: INVOCATION_SESSION_VERSION,
        })
    }

    /// The tool invocations that the current incarnation started.
    async fn tool_starts(&self) -> anyhow::Result<usize> {
        let oplog = self
            .probe
            .user
            .get_oplog(&self.agent, OplogIndex::INITIAL)
            .await?;
        Ok(oplog
            .invocation_starts()
            .into_iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(start)
                        if matches!(start.invocation, PublicAgentInvocation::ExternalTool(_))
                )
            })
            .count())
    }
}

/// The probe after a deployment that changed nothing in its components. The agent keeps its
/// component revision, so its tools resolve to the new deployment.
struct Redeployed {
    recreated: Recreated,
    stale: DeploymentRevision,
    current: DeploymentRevision,
}

impl Redeployed {
    async fn deploy(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let probe = HostedProbe::deploy(deps).await?;
        let agent = OwnedAgentId::new(probe.env.id, &probe.agent);
        let fingerprint = probe.user.get_worker_metadata(&agent).await?.fingerprint;
        let stale = probe.user.get_last_deployment_revision(&probe.env.id)?;
        let current = probe
            .user
            .deploy_environment_with(probe.env.id, |deployment| {
                deployment
                    .retry_policy_defaults
                    .push(DeploymentRetryPolicyDefault {
                        name: "matches-nothing".to_string(),
                        priority: 0,
                        predicate: ApiPredicate::False(ApiPredicateFalse {}),
                        policy: ApiRetryPolicy::Never(ApiNeverPolicy {}),
                    });
            })
            .await?
            .revision;
        assert!(current > stale, "the deployment changed");
        let redeployed = Self {
            recreated: Recreated {
                probe,
                agent,
                stale: fingerprint,
                current: fingerprint,
            },
            stale,
            current,
        };
        redeployed.run_on_the_current_revision(deps).await?;
        Ok(redeployed)
    }

    /// Runs the tool pinned to the current revision until the executor accepts it. The executor
    /// drops its cached tool deployment when the registry notifies it of the deployment, which
    /// happens after the deployment returns.
    async fn run_on_the_current_revision(
        &self,
        deps: &EnvBasedTestDependencies,
    ) -> anyhow::Result<()> {
        let probe = &self.recreated.probe;
        let client = deps
            .worker_service()
            .agent_http_client(&probe.user.token)
            .await;
        for _ in 0..100 {
            match client
                .invoke_tool(
                    &probe.env.id.0,
                    Some(&IdempotencyKey::fresh().value),
                    &self.rest_request(self.current)?,
                )
                .await
            {
                Ok(response) => {
                    assert_eq!(
                        rest_observation(response.result)?.golem_agent_id,
                        Some(probe.agent.to_string()),
                        "the current deployment revision runs the tool"
                    );
                    return Ok(());
                }
                Err(golem_client::Error::Item(error))
                    if error.code() == Some(error_code::DEPLOYMENT_REVISION_MISMATCH) =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::bail!(
            "the executor did not see deployment revision {}",
            self.current
        )
    }

    fn rest_request(
        &self,
        expected_deployment_revision: DeploymentRevision,
    ) -> anyhow::Result<NativeToolInvocationRequest> {
        Ok(NativeToolInvocationRequest {
            expected_deployment_revision: Some(expected_deployment_revision.get()),
            ..self.recreated.rest_request(self.recreated.current)?
        })
    }

    fn session_start(
        &self,
        expected_deployment_revision: DeploymentRevision,
    ) -> anyhow::Result<PublicClientMessage> {
        let mut start = self.recreated.session_start(self.recreated.current)?;
        if let PublicClientMessage::ToolStart {
            expected_deployment_revision: expected,
            ..
        } = &mut start
        {
            *expected = Some(expected_deployment_revision);
        }
        Ok(start)
    }
}

/// The universal pass-through middleware of the streaming middleware component.
const PASS_THROUGH: &str = "streaming-universal-pass-through";

/// Where a deployment puts the provisioned file of the probe's tool.
#[derive(Clone, Copy, Debug)]
enum FilesOn {
    /// The tool itself.
    Tool,
    /// Only a middleware on the agent's binding of the tool; the tool itself has no files.
    Middleware,
}

/// The probe after a deployment that gave its tool, or a middleware in its chain, a provisioned
/// file.
struct WithFiles {
    recreated: Recreated,
}

impl WithFiles {
    async fn deploy(deps: &EnvBasedTestDependencies, files_on: FilesOn) -> anyhow::Result<Self> {
        let probe = HostedProbe::deploy(deps).await?;
        let agent = OwnedAgentId::new(probe.env.id, &probe.agent);
        let fingerprint = probe.user.get_worker_metadata(&agent).await?.fingerprint;
        let file = IFSEntry {
            source_path: PathBuf::from("initial-file-system/files/foo.txt"),
            target_path: CanonicalFilePath::from_abs_str("/config/foo.txt")
                .map_err(anyhow::Error::msg)?,
            permissions: AgentFilePermissions::ReadOnly,
        };
        let (_archive_dir, archive) =
            build_ifs_archive(deps.component_directory(), std::slice::from_ref(&file)).await?;
        let mut archive = Some(tokio::fs::read(&archive).await?);
        let provision = ToolProvisionConfigUpdate {
            config: None,
            env: None,
            plugin_updates: Vec::new(),
            files_to_add_or_update: BTreeMap::from([(
                ArchiveFilePath(file.target_path.clone()),
                AgentFileOptions {
                    target_path: AgentFilePath(file.target_path.clone()),
                    permissions: file.permissions,
                },
            )]),
            files_to_remove: Vec::new(),
            file_permission_updates: BTreeMap::new(),
        };
        let client = probe.user.registry_service_client().await;
        let tool_config = match files_on {
            FilesOn::Tool => ToolDeploymentConfigUpdate {
                provision: Some(provision),
                environment_binding: Default::default(),
                component_bindings: None,
                agent_bindings: None,
            },
            FilesOn::Middleware => {
                let middleware = probe
                    .user
                    .component(
                        &probe.env.id,
                        "golem_it_tool_streaming_rust_middleware_release",
                    )
                    .store()
                    .await?;
                client
                    .update_component(
                        &middleware.id.0,
                        &ComponentUpdate {
                            tool_middleware_provision_config_updates: Some(BTreeMap::from([(
                                PASS_THROUGH.try_into().map_err(anyhow::Error::msg)?,
                                provision,
                            )])),
                            ..component_update(middleware.revision)
                        },
                        None::<Vec<u8>>,
                        archive.take(),
                    )
                    .await?;
                ToolDeploymentConfigUpdate {
                    provision: None,
                    environment_binding: Default::default(),
                    component_bindings: None,
                    agent_bindings: Some(BTreeMap::from([(
                        AgentTypeName("EnvOverlayCaller".to_string()),
                        ToolBindingInput {
                            middleware: Some(vec![ToolMiddlewareInstallation {
                                name: PASS_THROUGH.try_into().map_err(anyhow::Error::msg)?,
                                version: None,
                                parameters: NormalizedJsonValue::new(serde_json::json!({})),
                                account: None,
                                secret_keys_readable: None,
                                secret_keys_revealable: None,
                                filesystem_access: Default::default(),
                            }]),
                            ..Default::default()
                        },
                    )])),
                }
            }
        };
        client
            .update_component(
                &probe.provider.id.0,
                &ComponentUpdate {
                    tool_deployment_config_updates: Some(BTreeMap::from([(
                        PROBE.try_into().map_err(anyhow::Error::msg)?,
                        tool_config,
                    )])),
                    ..component_update(probe.provider.revision)
                },
                None::<Vec<u8>>,
                archive,
            )
            .await?;
        probe.user.deploy_environment(probe.env.id).await?;
        let with_files = Self {
            recreated: Recreated {
                probe,
                agent,
                stale: fingerprint,
                current: fingerprint,
            },
        };
        with_files.wait_for_the_files(deps).await?;
        Ok(with_files)
    }

    fn rest_request(&self, refuse: bool) -> anyhow::Result<NativeToolInvocationRequest> {
        Ok(NativeToolInvocationRequest {
            refuse_provisioned_files: Some(refuse),
            ..self.recreated.rest_request(self.recreated.current)?
        })
    }

    fn session_start(&self, refuse: bool) -> anyhow::Result<PublicClientMessage> {
        let mut start = self.recreated.session_start(self.recreated.current)?;
        if let PublicClientMessage::ToolStart {
            refuse_provisioned_files,
            ..
        } = &mut start
        {
            *refuse_provisioned_files = refuse;
        }
        Ok(start)
    }

    /// Sends starts that refuse files until the executor selects the tool from the deployment
    /// with the file. The executor drops its cached tool deployment when the registry notifies
    /// it of the deployment, which happens after the deployment returns, so an earlier start
    /// still runs the tool without the file.
    async fn wait_for_the_files(&self, deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
        let probe = &self.recreated.probe;
        let client = deps
            .worker_service()
            .agent_http_client(&probe.user.token)
            .await;
        for _ in 0..100 {
            match client
                .invoke_tool(
                    &probe.env.id.0,
                    Some(&IdempotencyKey::fresh().value),
                    &self.rest_request(true)?,
                )
                .await
            {
                Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
                Err(golem_client::Error::Item(error))
                    if error.code() == Some(error_code::TOOL_PROVISIONS_FILES) =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::bail!("the executor did not select the tool with its provisioned file")
    }
}

/// The probe after a deployment that no longer binds its tool to the agent's type.
struct Unbound {
    recreated: Recreated,
    stale: DeploymentRevision,
}

impl Unbound {
    async fn deploy(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let probe = HostedProbe::deploy(deps).await?;
        let agent = OwnedAgentId::new(probe.env.id, &probe.agent);
        let fingerprint = probe.user.get_worker_metadata(&agent).await?.fingerprint;
        let stale = probe.user.get_last_deployment_revision(&probe.env.id)?;
        let update = ComponentUpdate {
            tool_deployment_config_updates: Some(BTreeMap::from([(
                PROBE.try_into().map_err(anyhow::Error::msg)?,
                ToolDeploymentConfigUpdate {
                    provision: None,
                    environment_binding: Default::default(),
                    component_bindings: None,
                    agent_bindings: Some(BTreeMap::new()),
                },
            )])),
            ..component_update(probe.provider.revision)
        };
        probe
            .user
            .registry_service_client()
            .await
            .update_component(
                &probe.provider.id.0,
                &update,
                None::<Vec<u8>>,
                None::<Vec<u8>>,
            )
            .await?;
        let current = probe.user.deploy_environment(probe.env.id).await?.revision;
        assert!(current > stale, "the deployment changed");
        let unbound = Self {
            recreated: Recreated {
                probe,
                agent,
                stale: fingerprint,
                current: fingerprint,
            },
            stale,
        };
        unbound.wait_for_the_unbinding(deps).await?;
        Ok(unbound)
    }

    /// Sends unpinned requests until one fails because the tool is not bound. The services drop
    /// their cached tool deployment when the registry notifies them of the deployment, which
    /// happens after the deployment returns, so an earlier request still runs the tool.
    async fn wait_for_the_unbinding(&self, deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
        let probe = &self.recreated.probe;
        let client = deps
            .worker_service()
            .agent_http_client(&probe.user.token)
            .await;
        for _ in 0..100 {
            match client
                .invoke_tool(
                    &probe.env.id.0,
                    Some(&IdempotencyKey::fresh().value),
                    &self.recreated.rest_request(self.recreated.current)?,
                )
                .await
            {
                Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
                Err(golem_client::Error::Item(_)) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::bail!("the services did not see the deployment without the binding")
    }

    fn rest_request(&self) -> anyhow::Result<NativeToolInvocationRequest> {
        Ok(NativeToolInvocationRequest {
            expected_deployment_revision: Some(self.stale.get()),
            ..self.recreated.rest_request(self.recreated.current)?
        })
    }

    fn session_start(&self) -> anyhow::Result<PublicClientMessage> {
        let mut start = self.recreated.session_start(self.recreated.current)?;
        if let PublicClientMessage::ToolStart {
            expected_deployment_revision,
            ..
        } = &mut start
        {
            *expected_deployment_revision = Some(self.stale);
        }
        Ok(start)
    }
}

#[test]
#[timeout("4m")]
async fn rest_tool_invocation_that_refuses_files_conflicts_on_a_tool_with_files(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    rest_refusal_of_files(deps, FilesOn::Tool).await
}

#[test]
#[timeout("4m")]
async fn rest_tool_invocation_that_refuses_files_conflicts_on_a_middleware_with_files(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    rest_refusal_of_files(deps, FilesOn::Middleware).await
}

async fn rest_refusal_of_files(
    deps: &EnvBasedTestDependencies,
    files_on: FilesOn,
) -> anyhow::Result<()> {
    let fixture = WithFiles::deploy(deps, files_on).await?;
    let probe = &fixture.recreated.probe;
    let client = deps
        .worker_service()
        .agent_http_client(&probe.user.token)
        .await;

    let starts_before = fixture.recreated.tool_starts().await?;
    let refused = client
        .invoke_tool(
            &probe.env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &fixture.rest_request(true)?,
        )
        .await;
    let starts_after = fixture.recreated.tool_starts().await?;
    let allowed = client
        .invoke_tool(
            &probe.env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &fixture.rest_request(false)?,
        )
        .await?;

    assert_api_error(&refused, 409, error_code::TOOL_PROVISIONS_FILES);
    assert_eq!(
        starts_after, starts_before,
        "a request that refuses files starts nothing"
    );
    assert_eq!(
        rest_observation(allowed.result)?.golem_agent_id,
        Some(probe.agent.to_string()),
        "a request that does not refuse files runs the tool"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn session_tool_start_that_refuses_files_is_rejected_on_a_tool_with_files(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    session_refusal_of_files(deps, FilesOn::Tool).await
}

#[test]
#[timeout("4m")]
async fn session_tool_start_that_refuses_files_is_rejected_on_a_middleware_with_files(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    session_refusal_of_files(deps, FilesOn::Middleware).await
}

async fn session_refusal_of_files(
    deps: &EnvBasedTestDependencies,
    files_on: FilesOn,
) -> anyhow::Result<()> {
    let fixture = WithFiles::deploy(deps, files_on).await?;
    let probe = &fixture.recreated.probe;

    let starts_before = fixture.recreated.tool_starts().await?;
    let refused = PublicInvocationSocket::run_to_terminal(
        deps,
        probe.env.id,
        &probe.user.token,
        fixture.session_start(true)?,
    )
    .await?;
    let starts_after = fixture.recreated.tool_starts().await?;
    let allowed = PublicInvocationSocket::run_to_terminal(
        deps,
        probe.env.id,
        &probe.user.token,
        fixture.session_start(false)?,
    )
    .await?;

    assert!(
        matches!(
            &refused[..],
            [PublicServerMessage::InvocationRejected {
                code: PublicErrorCode::ToolProvisionsFiles,
                ..
            }]
        ),
        "a start that refuses files is rejected: {refused:?}"
    );
    assert_eq!(
        starts_after, starts_before,
        "a start that refuses files starts nothing"
    );
    assert!(
        matches!(
            allowed.last(),
            Some(PublicServerMessage::InvocationFinished { .. })
        ),
        "a start that does not refuse files runs the tool: {allowed:?}"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn rest_tool_invocation_pinned_to_a_replaced_deployment_conflicts_and_runs_nothing(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = Redeployed::deploy(deps).await?;
    let probe = &fixture.recreated.probe;
    let client = deps
        .worker_service()
        .agent_http_client(&probe.user.token)
        .await;

    let starts_before = fixture.recreated.tool_starts().await?;
    let stale = client
        .invoke_tool(
            &probe.env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &fixture.rest_request(fixture.stale)?,
        )
        .await;
    let starts_after = fixture.recreated.tool_starts().await?;

    assert_api_error(&stale, 409, error_code::DEPLOYMENT_REVISION_MISMATCH);
    assert_eq!(
        starts_after, starts_before,
        "a request pinned to the replaced deployment starts nothing"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn session_tool_start_pinned_to_a_replaced_deployment_conflicts_and_runs_nothing(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = Redeployed::deploy(deps).await?;
    let probe = &fixture.recreated.probe;

    let starts_before = fixture.recreated.tool_starts().await?;
    let stale = PublicInvocationSocket::run_to_terminal(
        deps,
        probe.env.id,
        &probe.user.token,
        fixture.session_start(fixture.stale)?,
    )
    .await?;
    let starts_after = fixture.recreated.tool_starts().await?;
    let current = PublicInvocationSocket::run_to_terminal(
        deps,
        probe.env.id,
        &probe.user.token,
        fixture.session_start(fixture.current)?,
    )
    .await?;

    assert!(
        matches!(
            &stale[..],
            [PublicServerMessage::InvocationRejected {
                code: PublicErrorCode::DeploymentRevisionMismatch,
                ..
            }]
        ),
        "a start pinned to the replaced deployment conflicts: {stale:?}"
    );
    assert_eq!(
        starts_after, starts_before,
        "a start pinned to the replaced deployment starts nothing"
    );
    assert!(
        matches!(
            current.last(),
            Some(PublicServerMessage::InvocationFinished { .. })
        ),
        "the current deployment revision runs the tool: {current:?}"
    );
    Ok(())
}

/// The deployment that the request names had the tool. The current one does not bind it, so the
/// request conflicts on the revision before any lookup reports the missing binding.
#[test]
#[timeout("4m")]
async fn rest_tool_invocation_pinned_to_a_deployment_with_the_tool_conflicts_after_its_removal(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = Unbound::deploy(deps).await?;
    let probe = &fixture.recreated.probe;
    let client = deps
        .worker_service()
        .agent_http_client(&probe.user.token)
        .await;

    let starts_before = fixture.recreated.tool_starts().await?;
    let stale = client
        .invoke_tool(
            &probe.env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &fixture.rest_request()?,
        )
        .await;

    assert_api_error(&stale, 409, error_code::DEPLOYMENT_REVISION_MISMATCH);
    assert_eq!(
        fixture.recreated.tool_starts().await?,
        starts_before,
        "a request pinned to the replaced deployment starts nothing"
    );
    Ok(())
}

/// The session form of
/// `rest_tool_invocation_pinned_to_a_deployment_with_the_tool_conflicts_after_its_removal`.
#[test]
#[timeout("4m")]
async fn session_tool_start_pinned_to_a_deployment_with_the_tool_conflicts_after_its_removal(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = Unbound::deploy(deps).await?;
    let probe = &fixture.recreated.probe;

    let starts_before = fixture.recreated.tool_starts().await?;
    let stale = PublicInvocationSocket::run_to_terminal(
        deps,
        probe.env.id,
        &probe.user.token,
        fixture.session_start()?,
    )
    .await?;

    assert!(
        matches!(
            &stale[..],
            [PublicServerMessage::InvocationRejected {
                code: PublicErrorCode::DeploymentRevisionMismatch,
                ..
            }]
        ),
        "a start pinned to the replaced deployment conflicts: {stale:?}"
    );
    assert_eq!(
        fixture.recreated.tool_starts().await?,
        starts_before,
        "a start pinned to the replaced deployment starts nothing"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn rest_tool_invocation_with_a_stale_fingerprint_is_not_found_and_runs_nothing(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = Recreated::deploy(deps).await?;
    let client = deps
        .worker_service()
        .agent_http_client(&fixture.probe.user.token)
        .await;

    let stale = client
        .invoke_tool(
            &fixture.probe.env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &fixture.rest_request(fixture.stale)?,
        )
        .await;
    let stale_starts = fixture.tool_starts().await?;
    let fresh_owner = client
        .invoke_tool(
            &fixture.probe.env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &NativeToolInvocationRequest {
                agent_id: None,
                component_id: Some(fixture.probe.caller.0),
                ..fixture.rest_request(fixture.current)?
            },
        )
        .await;
    let current = client
        .invoke_tool(
            &fixture.probe.env.id.0,
            Some(&IdempotencyKey::fresh().value),
            &fixture.rest_request(fixture.current)?,
        )
        .await?;

    assert_api_error(&stale, 404, error_code::AGENT_NOT_FOUND);
    assert_api_error(&fresh_owner, 400, error_code::TYPE_CHECKER_ERROR);
    assert_eq!(
        stale_starts, 0,
        "a request for the old incarnation starts nothing on the new one"
    );
    assert_eq!(
        rest_observation(current.result)?,
        EnvOverlayObservation {
            term: Some(OWNER_TERM.to_string()),
            columns: None,
            lines: None,
            golem_agent_id: Some(fixture.probe.agent.to_string()),
        },
        "the current fingerprint runs the tool"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn session_tool_start_with_a_stale_fingerprint_is_not_found_and_runs_nothing(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = Recreated::deploy(deps).await?;
    let token = &fixture.probe.user.token;
    let environment_id = fixture.probe.env.id;

    let stale = PublicInvocationSocket::run_to_terminal(
        deps,
        environment_id,
        token,
        fixture.session_start(fixture.stale)?,
    )
    .await?;
    let stale_starts = fixture.tool_starts().await?;
    let current = PublicInvocationSocket::run_to_terminal(
        deps,
        environment_id,
        token,
        fixture.session_start(fixture.current)?,
    )
    .await?;

    assert!(
        matches!(
            &stale[..],
            [PublicServerMessage::InvocationRejected {
                code: PublicErrorCode::NotFound,
                ..
            }]
        ),
        "a start for the old incarnation is not found: {stale:?}"
    );
    assert_eq!(
        stale_starts, 0,
        "a start for the old incarnation starts nothing on the new one"
    );
    assert!(
        matches!(
            current.last(),
            Some(PublicServerMessage::InvocationFinished { .. })
        ),
        "the current fingerprint runs the tool: {current:?}"
    );
    Ok(())
}
