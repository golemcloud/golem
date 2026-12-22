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

pub mod component_introspection;

#[cfg(test)]
test_r::enable!();
#[cfg(test)]
mod tests;

use crate::component_introspection::metadata;
use crate::component_introspection::wit_parser::WitAnalysisContext;
use crate::component_introspection::{AnalysisFailure, AnalysisResult, TopLevelExport};
use golem_common::SafeDisplay;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::component_metadata::{
    AgentTypeProvisionConfig, ComponentMetadata, ComponentProvisionConfig, KnownExports,
    LinearMemory, ProducerField, Producers, VersionedName,
};
use golem_common::model::tool::{ToolDeploymentMetadata, ToolName};
use golem_common::model::tool_middleware::{ToolMiddlewareDeploymentMetadata, ToolMiddlewareName};
use golem_common::schema::agent::AgentTypeSchema;
use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};

pub fn analyse_component(
    data: &[u8],
    agent_types: Vec<AgentTypeSchema>,
    agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig>,
    tools: BTreeMap<ToolName, ToolDeploymentMetadata>,
    tool_middlewares: BTreeMap<ToolMiddlewareName, ToolMiddlewareDeploymentMetadata>,
) -> Result<ComponentMetadata, ComponentProcessingError> {
    analyse_component_with_config(
        data,
        ComponentProvisionConfig::default(),
        agent_types,
        agent_type_provision_configs,
        tools,
        tool_middlewares,
    )
}

pub fn analyse_component_with_config(
    data: &[u8],
    component_provision_config: ComponentProvisionConfig,
    agent_types: Vec<AgentTypeSchema>,
    agent_type_provision_configs: BTreeMap<AgentTypeName, AgentTypeProvisionConfig>,
    tools: BTreeMap<ToolName, ToolDeploymentMetadata>,
    tool_middlewares: BTreeMap<ToolMiddlewareName, ToolMiddlewareDeploymentMetadata>,
) -> Result<ComponentMetadata, ComponentProcessingError> {
    let raw = analyse_raw_component(data)?;
    Ok(ComponentMetadata::from_analysed_parts(
        raw.known_exports,
        raw.producers.into_iter().map(convert_producers).collect(),
        raw.memories,
        component_provision_config,
        agent_types,
        agent_type_provision_configs,
        tools,
        tool_middlewares,
    ))
}

fn convert_memory(value: wasmparser::MemoryType) -> LinearMemory {
    LinearMemory {
        initial: value.initial * LinearMemory::PAGE_SIZE,
        maximum: value.maximum.map(|m| m * LinearMemory::PAGE_SIZE),
        shared: value.shared,
    }
}

/// Interface name prefixes used to identify known Golem capabilities.
const AGENT_GUEST_PREFIX: &str = "golem:agent/guest";
const SAVE_SNAPSHOT_PREFIX: &str = "golem:api/save-snapshot";
const LOAD_SNAPSHOT_PREFIX: &str = "golem:api/load-snapshot";
const OPLOG_PROCESSOR_PREFIX: &str = "golem:api/oplog-processor";
const TOOL_GUEST_PREFIX: &str = "golem:tool/guest";
const TOOL_MIDDLEWARE_GUEST_PREFIX: &str = "golem:tool/tool-middleware-guest";

fn record_known_export(
    slot: &mut Option<String>,
    capability_name: &str,
    export_name: &str,
) -> AnalysisResult<()> {
    match slot {
        Some(previous) => Err(AnalysisFailure::failed(format!(
            "Duplicate {capability_name} export: found both {previous} and {export_name}"
        ))),
        None => {
            *slot = Some(export_name.to_string());
            Ok(())
        }
    }
}

/// Extract a `KnownExports` index from the top-level exports.
/// Only instance exports are considered; each supported interface prefix
/// is matched at most once (the exact versioned name is stored).
pub fn extract_known_exports(exports: &[TopLevelExport]) -> AnalysisResult<KnownExports> {
    let mut known = KnownExports::default();

    for export in exports {
        if let TopLevelExport::Instance(instance) = export {
            let name = &instance.name;
            if name == AGENT_GUEST_PREFIX || name.starts_with(&format!("{AGENT_GUEST_PREFIX}@")) {
                record_known_export(&mut known.agent_guest_interface, "agent guest", name)?;
            } else if name == SAVE_SNAPSHOT_PREFIX
                || name.starts_with(&format!("{SAVE_SNAPSHOT_PREFIX}@"))
            {
                record_known_export(&mut known.save_snapshot_interface, "save snapshot", name)?;
            } else if name == LOAD_SNAPSHOT_PREFIX
                || name.starts_with(&format!("{LOAD_SNAPSHOT_PREFIX}@"))
            {
                record_known_export(&mut known.load_snapshot_interface, "load snapshot", name)?;
            } else if name == OPLOG_PROCESSOR_PREFIX
                || name.starts_with(&format!("{OPLOG_PROCESSOR_PREFIX}@"))
            {
                record_known_export(
                    &mut known.oplog_processor_interface,
                    "oplog processor",
                    name,
                )?;
            } else if name == TOOL_GUEST_PREFIX
                || name.starts_with(&format!("{TOOL_GUEST_PREFIX}@"))
            {
                record_known_export(&mut known.tool_guest_interface, "tool guest", name)?;
            } else if name == TOOL_MIDDLEWARE_GUEST_PREFIX
                || name.starts_with(&format!("{TOOL_MIDDLEWARE_GUEST_PREFIX}@"))
            {
                record_known_export(
                    &mut known.tool_middleware_guest_interface,
                    "tool middleware guest",
                    name,
                )?;
            }
        }
    }

    Ok(known)
}

pub fn analyse_raw_component(
    data: &[u8],
) -> Result<RawComponentMetadata, ComponentProcessingError> {
    let wit_analysis = WitAnalysisContext::new(data).map_err(ComponentProcessingError::Analysis)?;

    let exports = wit_analysis
        .get_top_level_exports()
        .map_err(ComponentProcessingError::Analysis)?;

    for warning in wit_analysis.warnings() {
        tracing::warn!("Wit analysis warning: {}", warning);
    }

    let known_exports =
        extract_known_exports(&exports).map_err(ComponentProcessingError::Analysis)?;

    let memories = wit_analysis
        .linear_memories()
        .iter()
        .copied()
        .map(convert_memory)
        .collect();

    let producers = wit_analysis.producers().to_vec();

    Ok(RawComponentMetadata {
        known_exports,
        producers,
        memories,
    })
}

fn convert_producers(value: metadata::Producers) -> Producers {
    Producers {
        fields: value
            .fields
            .into_iter()
            .map(convert_producer_field)
            .collect(),
    }
}

fn convert_producer_field(value: metadata::ProducersField) -> ProducerField {
    ProducerField {
        name: value.name,
        values: value
            .values
            .into_iter()
            .map(|value| VersionedName {
                name: value.name,
                version: value.version,
            })
            .collect(),
    }
}

/// Raw component metadata as returned by component introspection.
#[derive(Default)]
pub struct RawComponentMetadata {
    pub known_exports: KnownExports,
    pub producers: Vec<metadata::Producers>,
    pub memories: Vec<LinearMemory>,
}

#[derive(Debug, thiserror::Error)]
pub enum ComponentProcessingError {
    Parsing(String),
    Analysis(AnalysisFailure),
    Metadata(String),
}

impl SafeDisplay for ComponentProcessingError {
    fn to_safe_string(&self) -> String {
        match self {
            ComponentProcessingError::Parsing(_) => self.to_string(),
            ComponentProcessingError::Analysis(_) => self.to_string(),
            ComponentProcessingError::Metadata(_) => self.to_string(),
        }
    }
}

impl Display for ComponentProcessingError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            ComponentProcessingError::Parsing(e) => write!(f, "Parsing error: {e}"),
            ComponentProcessingError::Analysis(source) => {
                let AnalysisFailure { reason } = source;
                write!(f, "Analysis error: {reason}")
            }
            ComponentProcessingError::Metadata(e) => write!(f, "Metadata error: {e}"),
        }
    }
}
