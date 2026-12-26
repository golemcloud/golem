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

use crate::agent_id_display::{SourceLanguage, render_schema_value, render_type_for_language};
use crate::model::cli_output::StructuredOutput;
use crate::model::masking::Masked;
use crate::model::text_format::*;
use golem_client::model::SharedConfig;
use golem_common::model::shared_config::stored_value_schema;
use serde_derive::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedConfigCreateView(pub SharedConfig);

impl Masked for SharedConfigCreateView {}

impl MessageWithFields for SharedConfigCreateView {
    fn message(&self) -> String {
        format!(
            "Created shared config {}",
            format_message_highlight(&self.0.path)
        )
    }

    fn fields(&self) -> Vec<(String, String)> {
        shared_config_fields(&self.0)
    }
}

impl StructuredOutput for SharedConfigCreateView {
    const KIND: &'static str = "shared-config.create";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedConfigGetView(pub SharedConfig);

impl Masked for SharedConfigGetView {}

impl MessageWithFields for SharedConfigGetView {
    fn message(&self) -> String {
        format!("Shared config {}", format_message_highlight(&self.0.path))
    }

    fn fields(&self) -> Vec<(String, String)> {
        shared_config_fields(&self.0)
    }
}

impl StructuredOutput for SharedConfigGetView {
    const KIND: &'static str = "shared-config.get";
}

fn shared_config_fields(shared_config: &SharedConfig) -> Vec<(String, String)> {
    let language = SourceLanguage::default();
    let graph = &shared_config.schema;
    let mut fields = FieldsBuilder::new();

    fields
        .fmt_field(
            "Environment ID",
            &shared_config.environment_id.0,
            format_main_id,
        )
        .fmt_field("Path", &shared_config.path, format_main_id)
        .fmt_field("ID", &shared_config.id, format_id)
        .fmt_field("Revision", &shared_config.revision.get(), format_id)
        .fmt_field("Type", graph, |graph| {
            render_type_for_language(&language, graph, &graph.root, false)
        })
        .fmt_field("Value", &shared_config.value, |value| match value {
            Some(value) => {
                let stored = stored_value_schema(graph);
                render_schema_value(&stored, &stored.root, value.as_inner(), &language)
            }
            None => "(not initialized)".to_string(),
        });

    fields.build()
}
