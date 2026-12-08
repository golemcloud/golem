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

use crate::model::cli_output::StructuredOutput;
use crate::model::masking::Masked;
use crate::model::text_format::*;
use golem_common::base_model::render_config_path;
use golem_common::base_model::volume::Volume;
use serde_derive::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeEntryView(pub Volume);

impl Masked for VolumeEntryView {}

impl StructuredOutput for VolumeEntryView {
    const KIND: &'static str = "volume.entry";
}

impl MessageWithFields for VolumeEntryView {
    fn message(&self) -> String {
        format!("Volume {}", format_message_highlight(&self.0.name))
    }

    fn fields(&self) -> Vec<(String, String)> {
        let entry = &self.0;
        let mut fields = FieldsBuilder::new();
        fields
            .field("Revision", &entry.revision)
            .field("Bucket", &entry.config.bucket)
            .field("Prefix", &entry.config.prefix)
            .fmt_field("Region", &entry.config.region, |region| {
                region.escape_debug().to_string()
            })
            .fmt_field(
                "Endpoint",
                &entry
                    .config
                    .endpoint
                    .as_deref()
                    .unwrap_or("AWS SDK default"),
                |endpoint| endpoint.escape_debug().to_string(),
            )
            .field(
                "Auth reference",
                &render_config_path(entry.config.auth.segments()),
            );
        fields.build()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeListView {
    pub volumes: Vec<Volume>,
}

impl StructuredOutput for VolumeListView {
    const KIND: &'static str = "volume.list";
}

impl TextOutput for VolumeListView {
    fn log(&self) {
        let mut table = new_table_full_condensed(vec![
            Column::new("Name").fixed(),
            Column::new("Revision").fixed_right(),
            Column::new("Bucket").fixed(),
        ]);
        self.volumes.iter().for_each(|entry| {
            table.add_row(vec![
                entry.name.clone(),
                entry.revision.to_string(),
                entry.config.bucket.clone(),
            ]);
        });
        log_table(table);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeDeleteView {
    pub name: String,
}

impl Masked for VolumeDeleteView {}

impl StructuredOutput for VolumeDeleteView {
    const KIND: &'static str = "volume.delete";
}

impl MessageWithFields for VolumeDeleteView {
    fn message(&self) -> String {
        format!("Deleted volume {}", format_message_highlight(&self.name))
    }

    fn fields(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}
