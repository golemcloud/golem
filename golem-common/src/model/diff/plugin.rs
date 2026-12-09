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

use crate::base_model::component::InstalledPlugin;
use crate::model::diff::{DiffError, Diffable};
use serde::Serialize;
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInstallation {
    pub installation_name: String,
    pub priority: i32,
    pub name: String,
    pub version: String,
    /// The grant that made the plugin available. Absent for an installation from a component,
    /// where `version` is the hash of the processor component revision.
    pub grant_id: Option<Uuid>,
    pub parameters: BTreeMap<String, String>,
}

impl InstalledPlugin {
    pub fn to_diff(&self) -> PluginInstallation {
        PluginInstallation {
            installation_name: self.installation_name.clone(),
            priority: self.priority.0,
            name: self.plugin_name.clone(),
            version: self.plugin_version.clone(),
            grant_id: self.environment_plugin_grant_id.as_ref().map(|id| id.0),
            parameters: self.parameters.clone(),
        }
    }
}

impl Diffable for PluginInstallation {
    type DiffResult = PluginInstallationDiff;

    fn diff(new: &Self, current: &Self) -> Result<Option<Self::DiffResult>, DiffError> {
        let source_changed = new.grant_id != current.grant_id || new.name != current.name;
        let version_changed = new.version != current.version;
        let priority_changed = new.priority != current.priority;
        let parameters_changed = new.parameters != current.parameters;

        Ok(
            if source_changed || version_changed || priority_changed || parameters_changed {
                Some(PluginInstallationDiff {
                    source_changed,
                    version_changed,
                    priority_changed,
                    parameters_changed,
                })
            } else {
                None
            },
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInstallationDiff {
    /// A different grant, or a different processor component.
    pub source_changed: bool,
    /// The version of the installation differs. For a grant, it is the version of the plugin. For
    /// a processor component, it is the hash of the whole component revision, so a change of the
    /// Wasm, the environment, the files, the configuration or the permissions sets it. It is
    /// independent of `source_changed`: both are set when the source and the version differ.
    pub version_changed: bool,
    pub priority_changed: bool,
    pub parameters_changed: bool,
}
