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

use crate::agent_id_display::{SourceLanguage, parse_value_for_language};
use crate::command::api::shared_config::SharedConfigSubcommand;
use crate::command_handler::Handlers;
use crate::command_handler::secret::{guess_source_language, parse_type};
use crate::context::Context;
use crate::error::NonSuccessfulExit;
use crate::error::service::MapServiceError;
use crate::log::log_error;
use crate::model::environment::EnvironmentResolveMode;
use crate::model::shared_config::{SharedConfigCreateView, SharedConfigGetView};
use anyhow::bail;
use golem_client::api::SharedConfigsClient;
use golem_client::model::SharedConfigCreation;
use golem_common::model::agent_config::SharedConfigId;
use golem_common::model::shared_config::{SharedConfigPath, stored_value_schema};
use golem_common::schema::{ExternalSchemaValue, SchemaGraph, SchemaType, SchemaValue};
use std::sync::Arc;

pub struct SharedConfigCommandHandler {
    ctx: Arc<Context>,
}

impl SharedConfigCommandHandler {
    pub fn new(ctx: Arc<Context>) -> Self {
        Self { ctx }
    }

    pub async fn handle_command(&self, command: SharedConfigSubcommand) -> anyhow::Result<()> {
        match command {
            SharedConfigSubcommand::Create {
                path,
                schema,
                value,
                no_value: _,
            } => self.cmd_create(path, schema, value).await,
            SharedConfigSubcommand::Get { path, id } => self.cmd_get(path, id).await,
        }
    }

    async fn cmd_create(
        &self,
        path: SharedConfigPath,
        schema: String,
        value: Option<String>,
    ) -> anyhow::Result<()> {
        let environment = self
            .ctx
            .environment_handler()
            .resolve_environment(EnvironmentResolveMode::Any)
            .await?;

        let source_language = guess_source_language(&self.ctx).await;
        let schema = match parse_type(&schema, &source_language) {
            Ok(schema) => schema,
            Err(err) => {
                log_error(format!("Malformed shared config type provided: {err}"));
                bail!(NonSuccessfulExit);
            }
        };
        let value = match value
            .map(|value| parse_value(&value, &schema, &source_language))
            .transpose()
        {
            Ok(value) => value,
            Err(err) => {
                log_error(err);
                bail!(NonSuccessfulExit);
            }
        };

        let result = self
            .ctx
            .golem_clients()
            .await?
            .shared_configs
            .create_shared_config(
                &environment.environment_id.0,
                &SharedConfigCreation {
                    path,
                    schema,
                    value,
                },
            )
            .await
            .map_service_error()?;

        self.ctx
            .log_handler()
            .log_output(SharedConfigCreateView(result))?;

        Ok(())
    }

    async fn cmd_get(
        &self,
        path: Option<SharedConfigPath>,
        id: Option<SharedConfigId>,
    ) -> anyhow::Result<()> {
        let clients = self.ctx.golem_clients().await?;

        let result = if let Some(path) = path {
            let environment = self
                .ctx
                .environment_handler()
                .resolve_environment(EnvironmentResolveMode::Any)
                .await?;

            let result = clients
                .shared_configs
                .get_environment_shared_config(&environment.environment_id.0, &path.0)
                .await
                .map_service_error_not_found_as_opt()?;

            let Some(result) = result else {
                log_error(format!(
                    "Shared config with path '{path}' not found in environment"
                ));
                bail!(NonSuccessfulExit);
            };

            result
        } else if let Some(id) = id {
            clients
                .shared_configs
                .get_shared_config(&id.0)
                .await
                .map_service_error()?
        } else {
            log_error("Either path or id must be provided");
            bail!(NonSuccessfulExit);
        };

        self.ctx
            .log_handler()
            .log_output(SharedConfigGetView(result))?;

        Ok(())
    }
}

/// Parses a value in the syntax of `source_language`, or as schema value JSON, which the server
/// checks against the type. In both a secret is the UUID of the secret.
fn parse_value(
    input: &str,
    schema: &SchemaGraph,
    source_language: &SourceLanguage,
) -> Result<ExternalSchemaValue, String> {
    let stored = stored_value_schema(schema);
    if let Ok(value) = parse_value_for_language(input, &stored, &stored.root, source_language) {
        return ExternalSchemaValue::try_from(value);
    }
    match serde_json::from_str::<ExternalSchemaValue>(input) {
        Ok(value) => Ok(value),
        Err(_) if matches!(schema.root, SchemaType::String { .. }) => {
            ExternalSchemaValue::try_from(SchemaValue::String(input.to_string()))
        }
        Err(err) => Err(format!("Shared config value is not valid: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use test_r::test;

    use super::*;
    use golem_common::schema::{SchemaTypeDef, SecretSpec, TypeId};

    #[test]
    fn nested_secret_is_accepted_as_a_native_uuid() {
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let secret = SchemaType::secret(SecretSpec {
            inner: Box::new(SchemaType::string()),
            category: None,
        });
        let schema = SchemaGraph {
            defs: vec![SchemaTypeDef {
                id: TypeId::new("api-key"),
                name: None,
                body: secret.clone(),
            }],
            root: SchemaType::record_from_fields([
                ("inline", secret),
                ("named", SchemaType::ref_to(TypeId::new("api-key"))),
            ]),
        };
        let expected = SchemaValue::Record {
            fields: vec![SchemaValue::Uuid(id.parse().unwrap()); 2],
        };

        for language in [SourceLanguage::Rust, SourceLanguage::TypeScript] {
            let input = format!(r#"{{ inline: Uuid("{id}"), named: Uuid("{id}") }}"#);
            assert_eq!(
                parse_value(&input, &schema, &language).map(ExternalSchemaValue::into_inner),
                Ok(expected.clone())
            );
        }
    }
}
