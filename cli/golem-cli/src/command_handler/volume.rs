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
use crate::command::{VolumeSubcommand, VolumeTargetArgs};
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

pub async fn handle_command(ctx: &Arc<Context>, command: VolumeSubcommand) -> anyhow::Result<()> {
    let resolve = async |allow_create| {
        let environment = ctx
            .environment_handler()
            .resolve_environment_with_manifest_creation(EnvironmentResolveMode::Any, allow_create)
            .await?;
        let client = &ctx.golem_clients().await?.environment;
        Ok::<_, anyhow::Error>((environment.environment_id.0, client))
    };
    match command {
        VolumeSubcommand::Create { name, target } => {
            let creation = VolumeCreation {
                name,
                config: target.try_into()?,
            };
            let (env, client) = resolve(true).await?;
            let entry = client
                .create_volume(&env, &creation)
                .await
                .map_service_error()?;
            ctx.log_handler().log_output(VolumeEntryView(entry))?;
        }
        VolumeSubcommand::Update { name, target } => {
            let (env, client) = resolve(false).await?;
            let entry = client.get_volume(&env, &name).await.map_service_error()?;
            let entry = client
                .update_volume(
                    &env,
                    &name,
                    &entry.id.0,
                    &VolumeUpdate {
                        current_revision: entry.revision,
                        config: target.try_into()?,
                    },
                )
                .await
                .map_service_error()?;
            ctx.log_handler().log_output(VolumeEntryView(entry))?;
        }
        VolumeSubcommand::Delete { name } => {
            let (env, client) = resolve(false).await?;
            let entry = client.get_volume(&env, &name).await.map_service_error()?;
            client
                .delete_volume(&env, &name, &entry.id.0, entry.revision.get())
                .await
                .map_service_error()?;
            ctx.log_handler().log_output(VolumeDeleteView { name })?;
        }
        VolumeSubcommand::List => {
            let (env, client) = resolve(false).await?;
            let volumes = client.list_volumes(&env).await.map_service_error()?;
            ctx.log_handler().log_output(VolumeListView { volumes })?;
        }
    }
    Ok(())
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
