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

//! The update of an instance to a new component revision at the update point: the metadata of the
//! revision, the agent config and wallet cards of the new agent type, and the initial-file rule.
//! Metadata preparation is separate from initial-file installation and context application.
//! Both the p2 and the p3 replay paths use it.

use super::{DurableWorkerCtx, agent_initial_card_from_component_metadata, replace_wallet_cards};
use crate::services::agent_filesystem::{
    Error as FilesystemError, FilesystemGenerationHandle, update_initial_files,
};
use crate::services::component::ComponentService;
use crate::services::file_loader::FileLoader;
use crate::worker::agent_config::{effective_agent_config, validate_agent_config};
use crate::worker::owner_wallet::WalletCards;
use crate::workerctx::WorkerCtx;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::agent::TypedAgentConfigEntry;
use golem_common::model::component::{ComponentId, ComponentRevision, InitialAgentFile};
use golem_common::model::environment::EnvironmentId;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::component::Component;
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::sync::Arc;

/// Why the update of an instance to a new component revision failed, by its source.
#[derive(Debug)]
pub(crate) enum UpdateStateError {
    /// The metadata of the revision could not be fetched.
    Metadata(WorkerExecutorError),
    /// The revision has no agent type of this name.
    MissingAgentType(String),
    /// The agent config of the new agent type is not valid.
    Config(WorkerExecutorError),
    /// The initial wallet cards of the new agent type could not be built.
    WalletCards(WorkerExecutorError),
    /// The initial-file rule failed.
    InitialFiles(FilesystemError),
}

impl UpdateStateError {
    /// The executor error of the failure.
    pub(crate) fn to_worker_executor_error(&self) -> WorkerExecutorError {
        match self {
            Self::Metadata(error) | Self::Config(error) | Self::WalletCards(error) => error.clone(),
            Self::MissingAgentType(agent_type) => WorkerExecutorError::invalid_request(format!(
                "Agent type {agent_type} not found in updated agent metadata"
            )),
            Self::InitialFiles(error) => {
                crate::worker::start_outcome::update_point_filesystem_error(error)
            }
        }
    }
}

impl Display for UpdateStateError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.to_worker_executor_error(), formatter)
    }
}

/// What the update of an instance reads from its worker context before it fetches the metadata of
/// the revision.
pub(crate) struct RevisionUpdateInputs {
    pub(crate) component_service: Arc<dyn ComponentService>,
    pub(crate) component_id: Option<ComponentId>,
}

impl RevisionUpdateInputs {
    /// The inputs of `ctx`.
    pub(crate) fn of<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> Self {
        Self {
            component_service: ctx.state.component_service.clone(),
            component_id: ctx.owner_component_metadata().map(|component| component.id),
        }
    }
}

/// The Root filesystem generation to which a delivered revision update applies.
pub(crate) struct RevisionFileInputs {
    file_loader: Arc<FileLoader>,
    filesystem_generation_handle: FilesystemGenerationHandle,
    environment_id: EnvironmentId,
}

impl RevisionFileInputs {
    pub(crate) fn of<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> Self {
        Self {
            file_loader: ctx.state.file_loader.clone(),
            filesystem_generation_handle: ctx.filesystem_generation_handle(),
            environment_id: ctx.owned_agent_id.environment_id,
        }
    }
}

/// What the update of an instance reads from its worker context after it has fetched the metadata
/// of the revision: the parsed agent id and the initial agent config.
pub(crate) struct AgentInputs {
    pub(crate) agent_id: Option<ParsedAgentKey>,
    pub(crate) initial_agent_config: Vec<TypedAgentConfigEntry>,
}

impl AgentInputs {
    /// The inputs of `ctx`.
    pub(crate) fn of<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> Self {
        Self {
            agent_id: ctx.parsed_agent_id(),
            initial_agent_config: ctx.state.initial_agent_config.clone(),
        }
    }
}

type AgentState = (
    HashMap<Vec<String>, golem_common::schema::TypedSchemaValue>,
    WalletCards,
);

/// A prepared update whose wallet projection is validated before metadata installation.
pub(crate) struct RevisionUpdate {
    metadata: Component,
    agent_state: Option<AgentState>,
    initial_files: Vec<InitialAgentFile>,
}

impl RevisionUpdate {
    pub(crate) async fn apply_initial_files(
        &self,
        inputs: RevisionFileInputs,
    ) -> Result<(), UpdateStateError> {
        update_initial_files(
            &inputs.filesystem_generation_handle,
            inputs.file_loader,
            inputs.environment_id,
            self.initial_files.clone(),
        )
        .map_err(UpdateStateError::InitialFiles)?
        .await
        .map_err(UpdateStateError::InitialFiles)
    }

    pub(crate) fn project_wallet(
        &self,
        wallet: &mut crate::worker::owner_wallet::WalletSnapshot,
    ) -> Result<(), WorkerExecutorError> {
        if let Some((_, cards)) = &self.agent_state {
            replace_wallet_cards(&mut wallet.cards, &mut wallet.generation, cards.clone())?;
        }
        wallet.metadata = Some(Arc::new(self.metadata.clone()));
        Ok(())
    }

    pub(crate) fn install_metadata<Ctx: WorkerCtx>(&self, ctx: &mut DurableWorkerCtx<Ctx>) {
        assert_eq!(ctx.runtime, super::OwnerRuntime::Agent);
        ctx.state.component_metadata = Some(self.metadata.clone());
        ctx.executable =
            crate::workerctx::WorkerCtxExecutable::Component(Box::new(self.metadata.clone()));
        if let Some((config, _)) = &self.agent_state {
            ctx.state.agent_config = config.clone();
            ctx.state.cached_agent_config_retry_policies = None;
        }
    }
}

/// Fetches the revision metadata and builds its agent config, wallet cards and file declarations.
/// It calls `agent` only after the metadata fetch has succeeded. This does not change the filesystem.
pub(crate) async fn prepare_revision_update(
    inputs: RevisionUpdateInputs,
    new_revision: ComponentRevision,
    agent: impl FnOnce() -> AgentInputs,
) -> Result<RevisionUpdate, UpdateStateError> {
    let RevisionUpdateInputs {
        component_service,
        component_id,
    } = inputs;
    let metadata = component_service
        .get_metadata(
            component_id.ok_or_else(|| {
                UpdateStateError::Metadata(WorkerExecutorError::invalid_request(
                    "componentless owners cannot update a component",
                ))
            })?,
            Some(new_revision),
        )
        .await
        .map_err(UpdateStateError::Metadata)?;
    let AgentInputs {
        agent_id,
        initial_agent_config,
    } = agent();

    let provision_config = agent_id.as_ref().and_then(|agent_id| {
        metadata
            .metadata
            .agent_type_provision_configs()
            .get(&agent_id.agent_type)
            .cloned()
    });

    let agent_state = match &agent_id {
        Some(agent_id) => {
            let agent_type = metadata
                .metadata
                .find_agent_type_by_name_ref(&agent_id.agent_type)
                .ok_or_else(|| {
                    UpdateStateError::MissingAgentType(agent_id.agent_type.to_string())
                })?;
            let updated_agent_config = effective_agent_config(
                initial_agent_config,
                provision_config
                    .as_ref()
                    .map(|config| config.config.clone())
                    .unwrap_or_default(),
                &agent_type.config,
            );
            validate_agent_config(&updated_agent_config, agent_type)
                .map_err(UpdateStateError::Config)?;
            let initial_card = agent_initial_card_from_component_metadata(&metadata, agent_id)
                .map_err(UpdateStateError::WalletCards)?;
            Some((
                updated_agent_config,
                WalletCards::from(vec![(initial_card.card_id(), Arc::new(initial_card))]),
            ))
        }
        None => None,
    };

    Ok(RevisionUpdate {
        metadata,
        agent_state,
        initial_files: provision_config
            .as_ref()
            .map(|config| config.files.clone())
            .unwrap_or_default(),
    })
}
