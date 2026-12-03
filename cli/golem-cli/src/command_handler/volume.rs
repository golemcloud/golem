// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::args::parse_secret_path;
use crate::command::volume::{VolumeSubcommand, VolumeTargetArgs};
use crate::command_handler::Handlers;
use crate::context::Context;
use crate::error::service::MapServiceError;
use crate::model::environment::EnvironmentResolveMode;
use crate::model::volume::{VolumeDeleteView, VolumeEntryView, VolumeListView};
use golem_client::api::EnvironmentClient;
use golem_common::base_model::volume::{
    INVALID_VOLUME_AUTH, VolumeAuthPath, VolumeConfigInput, VolumeCreation, VolumeKind,
    VolumeUpdate,
};
use std::sync::Arc;

pub struct VolumeCommandHandler {
    ctx: Arc<Context>,
}

impl VolumeCommandHandler {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
    }

    pub async fn handle_command(&self, command: VolumeSubcommand) -> anyhow::Result<()> {
        match command {
            VolumeSubcommand::Create { name, target } => self.cmd_create(name, target).await,
            VolumeSubcommand::Update { name, target } => self.cmd_update(name, target).await,
            VolumeSubcommand::Delete { name } => self.cmd_delete(name).await,
            VolumeSubcommand::List => self.cmd_list().await,
        }
    }

    async fn cmd_create(&self, name: String, target: VolumeTargetArgs) -> anyhow::Result<()> {
        let creation = VolumeCreation {
            name,
            config: target.try_into()?,
        };
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let client = &self.ctx.golem_clients().await?.environment;
        let entry = client
            .create_volume(&environment.environment_id.0, &creation)
            .await
            .map_service_error()?;
        self.ctx.log_handler().log_output(VolumeEntryView(entry))?;
        Ok(())
    }

    async fn cmd_update(&self, name: String, target: VolumeTargetArgs) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let client = &self.ctx.golem_clients().await?.environment;
        let entry = client
            .get_volume(&environment.environment_id.0, &name)
            .await
            .map_service_error()?;
        let entry = client
            .update_volume(
                &entry.id.0,
                &VolumeUpdate {
                    current_revision: entry.revision,
                    config: target.try_into()?,
                },
            )
            .await
            .map_service_error()?;
        self.ctx.log_handler().log_output(VolumeEntryView(entry))?;
        Ok(())
    }

    async fn cmd_delete(&self, name: String) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let client = &self.ctx.golem_clients().await?.environment;
        let entry = client
            .get_volume(&environment.environment_id.0, &name)
            .await
            .map_service_error()?;
        client
            .delete_volume(&entry.id.0, entry.revision.get())
            .await
            .map_service_error()?;
        self.ctx
            .log_handler()
            .log_output(VolumeDeleteView { name })?;
        Ok(())
    }

    async fn cmd_list(&self) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;
        let client = &self.ctx.golem_clients().await?.environment;
        let volumes = client
            .list_volumes(&environment.environment_id.0)
            .await
            .map_service_error()?;
        self.ctx
            .log_handler()
            .log_output(VolumeListView { volumes })?;
        Ok(())
    }
}

impl TryFrom<VolumeTargetArgs> for VolumeConfigInput {
    type Error = anyhow::Error;

    fn try_from(value: VolumeTargetArgs) -> Result<Self, Self::Error> {
        Ok(Self {
            kind: VolumeKind::S3,
            endpoint: value.endpoint,
            bucket: value.bucket,
            prefix: value.prefix,
            region: value.region,
            auth: VolumeAuthPath(
                parse_secret_path(&value.auth).map_err(|_| anyhow::anyhow!(INVALID_VOLUME_AUTH))?,
            ),
        })
    }
}
