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

use crate::command::card::CardSubcommand;
use crate::command::shared_args::AccountScopeOptionalArgs;
use crate::command_handler::Handlers;
use crate::command_handler::agent::AgentCommandHandler;
use crate::context::Context;
use crate::error::NonSuccessfulExit;
use crate::error::service::MapServiceError;
use crate::model::agent::RawAgentId;
use crate::model::card::{
    ActorRevisionUpdate, AgentInitialCardAtCreationView, CardGetView, CardListView, CardRevokeView,
    DeclaredInitialCard, DeploymentInitialCardsView,
};
use crate::model::environment::EnvironmentResolveMode;
use anyhow::{anyhow, bail};
use golem_client::api::{CardClient, ComponentClient, WorkerClient};
use golem_common::model::OplogIndex;
use golem_common::model::agent::{AgentOrigin, UpdateRecord};
use golem_common::model::card::CardId;
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::oplog::PublicOplogEntry;
use std::sync::Arc;

pub struct CardCommandHandler {
    ctx: Arc<Context>,
}

#[derive(Clone, Copy, Debug)]
struct CardListFilter {
    include_root: bool,
    include_permission_shares: bool,
    include_environment_defaults: bool,
    include_agent_initials: bool,
    explicit_includes: bool,
}

impl CardListFilter {
    fn from_flags(
        include_root: bool,
        include_permission_shares: bool,
        include_environment_defaults: bool,
        include_agent_initials: bool,
    ) -> Self {
        let explicit_includes = include_root
            || include_permission_shares
            || include_environment_defaults
            || include_agent_initials;
        if explicit_includes {
            Self {
                include_root,
                include_permission_shares,
                include_environment_defaults,
                include_agent_initials,
                explicit_includes,
            }
        } else {
            Self {
                include_root: true,
                include_permission_shares: true,
                include_environment_defaults: true,
                include_agent_initials: true,
                explicit_includes,
            }
        }
    }
}

impl CardCommandHandler {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
    }

    pub async fn handle_command(&self, subcommand: CardSubcommand) -> anyhow::Result<()> {
        match subcommand {
            CardSubcommand::List {
                deployment: Some(deployment),
                ..
            } => self.cmd_list_deployment_initial_cards(deployment).await,
            CardSubcommand::List {
                agent: Some(agent),
                at_creation: true,
                ..
            } => self.cmd_list_agent_initial_card_at_creation(agent).await,
            CardSubcommand::List {
                account,
                agent,
                include_root,
                include_permission_shares,
                include_environment_defaults,
                include_agent_initials,
                ..
            } => {
                self.cmd_list(
                    account,
                    agent,
                    CardListFilter::from_flags(
                        include_root,
                        include_permission_shares,
                        include_environment_defaults,
                        include_agent_initials,
                    ),
                )
                .await
            }
            CardSubcommand::Get { card_id } => self.cmd_get(card_id).await,
            CardSubcommand::Revoke { card_id } => self.cmd_revoke(card_id).await,
        }
    }

    async fn cmd_list(
        &self,
        account: AccountScopeOptionalArgs,
        agent: Option<RawAgentId>,
        filter: CardListFilter,
    ) -> anyhow::Result<()> {
        if let Some(agent) = agent {
            if filter.explicit_includes {
                bail!("card list include flags cannot be used together with --actor");
            }
            return self.cmd_list_agent_wallet(agent).await;
        }

        let account_id = self
            .ctx
            .account_handler()
            .select_account_id_or_err(account)
            .await?;
        let cards = self
            .ctx
            .golem_clients()
            .await?
            .card
            .list_account_cards(
                &account_id.0,
                Some(filter.include_root),
                Some(filter.include_permission_shares),
                Some(filter.include_environment_defaults),
                Some(filter.include_agent_initials),
            )
            .await
            .map_service_error()?;

        self.ctx.log_handler().log_output(CardListView { cards })?;

        Ok(())
    }

    async fn cmd_list_agent_wallet(&self, agent: RawAgentId) -> anyhow::Result<()> {
        self.ctx.silence_app_context_init().await;

        let agent_handler = AgentCommandHandler::new(self.ctx.clone());
        let agent_id_match = agent_handler.match_agent_id(agent).await?;
        let agent_id = agent_handler.agent_id_of(&agent_id_match).await?;

        let cards = self
            .ctx
            .golem_clients()
            .await?
            .worker
            .get_agent_wallet(
                &agent_id_match.environment.environment_id.0,
                &agent_id.0,
                None,
            )
            .await
            .map_service_error()?;

        self.ctx.log_handler().log_output(CardListView { cards })?;

        Ok(())
    }

    /// The initial cards that the components of a deployment declared. The server lists only
    /// the components that the caller may view, so the view says that it can be partial.
    async fn cmd_list_deployment_initial_cards(
        &self,
        deployment: DeploymentRevision,
    ) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let components = self
            .ctx
            .golem_clients()
            .await?
            .component
            .list_deployment_components(&environment.environment_id.0, deployment.into())
            .await
            .map_service_error()?
            .values;

        let mut cards = Vec::new();
        for component in &components {
            cards.extend(DeclaredInitialCard::all_declared_by(component)?);
        }
        cards.sort_by(|left, right| {
            (&left.agent_type, &left.component_name)
                .cmp(&(&right.agent_type, &right.component_name))
        });

        self.ctx
            .log_handler()
            .log_output(DeploymentInitialCardsView::new(deployment.get(), cards))?;

        Ok(())
    }

    /// The initial card that the component revision declared which the agent was created with.
    /// It reads the agent's metadata, its first oplog entry and the component revision, so it
    /// does not load the agent. Each read checks its own permission; a refused read ends the
    /// command without output.
    async fn cmd_list_agent_initial_card_at_creation(
        &self,
        agent: RawAgentId,
    ) -> anyhow::Result<()> {
        self.ctx.silence_app_context_init().await;

        let agent_handler = AgentCommandHandler::new(self.ctx.clone());
        let metadata = agent_handler.agent_metadata_of(agent).await?;
        let agent_id = metadata.agent_id;
        let Some(agent_type) = metadata.agent_type_name.clone() else {
            bail!("Actor {agent_id} has no actor type, so it has no initial card of an actor type");
        };
        let component = agent_handler.recorded_component_of(&metadata).await?;

        let clients = self.ctx.golem_clients().await?;
        let first_entry = clients
            .worker
            .get_oplog_entry(
                &metadata.environment_id.0,
                &agent_id.0,
                OplogIndex::INITIAL.as_u64(),
                None,
                None,
                Some(&metadata.fingerprint.0),
                None,
                None,
                None,
            )
            .await
            .map_service_error()?
            .into_entry()
            .map_err(anyhow::Error::msg)?;
        let PublicOplogEntry::Create(create) = first_entry.entry else {
            bail!("The first oplog entry of actor {agent_id} is not a Create entry");
        };

        let creation_component = clients
            .component
            .get_component_revision(&component.id.0, create.component_revision.into())
            .await
            .map_service_error_not_found_as_opt()?
            .ok_or_else(|| {
                anyhow!(
                    "Revision {} of component {} was not found, or you may not view it",
                    create.component_revision,
                    component.component_name
                )
            })?;
        let card = DeclaredInitialCard::declared_by(&creation_component, &agent_type)?.ok_or_else(
            || {
                anyhow!(
                    "Revision {} of component {} declares no initial card for actor type {}",
                    create.component_revision,
                    component.component_name,
                    agent_type
                )
            },
        )?;

        let successful_updates = metadata
            .updates
            .iter()
            .filter_map(|update| match update {
                UpdateRecord::SuccessfulUpdate(update) => Some(ActorRevisionUpdate {
                    timestamp: update.timestamp,
                    target_revision: update.target_revision.get(),
                }),
                UpdateRecord::PendingUpdate(_) | UpdateRecord::FailedUpdate(_) => None,
            })
            .collect();

        self.ctx
            .log_handler()
            .log_output(AgentInitialCardAtCreationView::new(
                agent_id.0,
                metadata.origin == AgentOrigin::Forked,
                metadata.component_revision.get(),
                successful_updates,
                card,
            ))?;

        Ok(())
    }

    async fn cmd_get(&self, card_id: CardId) -> anyhow::Result<()> {
        let card = self
            .ctx
            .golem_clients()
            .await?
            .card
            .get_card(&card_id.0)
            .await
            .map_service_error()?;

        self.ctx.log_handler().log_output(CardGetView(card))?;

        Ok(())
    }

    async fn cmd_revoke(&self, card_id: CardId) -> anyhow::Result<()> {
        if !self
            .ctx
            .interactive_handler()
            .confirm_revoke_card(card_id)?
        {
            bail!(NonSuccessfulExit)
        }

        let response = self
            .ctx
            .golem_clients()
            .await?
            .card
            .revoke_card(&card_id.0)
            .await
            .map_service_error()?;

        self.ctx.log_handler().log_output(CardRevokeView {
            revoked_card_ids: response.revoked_card_ids,
        })?;

        Ok(())
    }
}
