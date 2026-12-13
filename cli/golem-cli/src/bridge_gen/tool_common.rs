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

use anyhow::{Context, anyhow, bail};
use golem_common::model::agent::{AgentMode, AgentTypeName, Snapshotting};
use golem_common::schema::agent::{
    AgentConstructorSchema, AgentMethodSchema, AgentTypeSchema, InputSchema, NamedField,
    OutputSchema,
};
use golem_common::schema::graph::{SchemaGraph, reachable_defs};
use golem_common::schema::tool::canonical::record_schema_from_field_graphs;
use golem_common::schema::tool::canonical::{CanonicalInputField, CanonicalSurfaceRef};
use golem_common::schema::tool::{CommandIndex, CommandNode, Tool};
use golem_schema::Empty;
use heck::ToUpperCamelCase;
use std::collections::BTreeSet;

/// Paths use the presented tree, never the RPC lookup name. Name allocation
/// follows declaration order, but command references use the original indices.
pub(super) struct ToolPlan {
    pub tool: Tool,
    commands: Vec<CommandPlan>,
    preorder: Vec<usize>,
}

#[derive(Default)]
struct CommandPlan {
    parent: Option<usize>,
    path: Vec<String>,
    provided: Vec<CanonicalSurfaceRef>,
}

pub(super) struct LeafFields {
    supplied: Vec<CanonicalInputField>,
    pub remaining: Vec<CanonicalInputField>,
}

impl ToolPlan {
    pub fn new(tool: Tool, invalid_child: &'static str) -> anyhow::Result<Self> {
        let mut plan = Self {
            commands: tool
                .commands
                .nodes
                .iter()
                .map(|_| CommandPlan::default())
                .collect(),
            preorder: Vec::new(),
            tool,
        };
        let mut pending = vec![(0, None::<usize>)];
        while let Some((index, parent)) = pending.pop() {
            let node = plan.tool.commands.nodes.get(index).context(invalid_child)?;
            if !plan.commands[index].path.is_empty() {
                bail!("command node {index} visited more than once");
            }
            let mut path = Vec::new();
            let mut provided = Vec::new();
            if let Some(parent) = parent {
                let ancestor = &plan.commands[parent];
                path.clone_from(&ancestor.path);
                provided.clone_from(&ancestor.provided);
                if !node.subcommands.is_empty() {
                    provided.extend(
                        global_surfaces(&plan.tool, index)
                            .into_iter()
                            .filter(|surface| !ancestor.provided.contains(surface)),
                    );
                }
            }
            path.push(node.name.clone());
            plan.commands[index] = CommandPlan {
                parent,
                path,
                provided,
            };
            plan.preorder.push(index);
            for child in node.subcommands.iter().rev() {
                pending.push((idx_to_usize(*child)?, Some(index)));
            }
        }
        Ok(plan)
    }

    pub fn preorder(&self) -> impl Iterator<Item = (usize, &CommandNode, &[String])> {
        self.preorder
            .iter()
            .map(|&i| (i, &self.tool.commands.nodes[i], &self.commands[i].path[1..]))
    }

    pub fn path(&self, index: usize) -> &[String] {
        &self.commands[index].path
    }

    pub fn reachable_path(&self, index: usize) -> anyhow::Result<&[String]> {
        let path = self.path(index);
        if path.is_empty() {
            bail!("command node {index} is not reachable from root");
        }
        Ok(path)
    }

    pub fn parent_of(&self, index: usize) -> anyhow::Result<usize> {
        self.commands[index]
            .parent
            .ok_or_else(|| anyhow!("command node {index} has no parent"))
    }

    pub fn accessor_fields(
        &self,
        index: usize,
        resolve: impl Fn(CanonicalSurfaceRef) -> anyhow::Result<CanonicalInputField>,
    ) -> anyhow::Result<Vec<CanonicalInputField>> {
        let command = &self.commands[index];
        let parent = self.parent_of(index)?;
        command.provided[self.commands[parent].provided.len()..]
            .iter()
            .copied()
            .map(resolve)
            .collect()
    }

    pub fn leaf_fields(
        &self,
        index: usize,
        resolve: impl Fn(CanonicalSurfaceRef) -> anyhow::Result<CanonicalInputField>,
    ) -> anyhow::Result<LeafFields> {
        let provided = &self.commands[index].provided;
        let supplied = provided
            .iter()
            .copied()
            .map(&resolve)
            .collect::<anyhow::Result<Vec<_>>>()?;
        let names = supplied
            .iter()
            .flat_map(field_names)
            .collect::<BTreeSet<_>>();
        let mut remaining = Vec::new();
        for surface in self.tool.canonical_input_surfaces(index) {
            let field = resolve(surface)?;
            if !provided.contains(&surface)
                && !field_names(&field).iter().any(|name| names.contains(name))
            {
                remaining.push(field);
            }
        }
        Ok(LeafFields {
            supplied,
            remaining,
        })
    }

    pub fn record_schema(&self, fields: &LeafFields) -> anyhow::Result<SchemaGraph> {
        let graphs = fields
            .supplied
            .iter()
            .chain(&fields.remaining)
            .map(|field| {
                (
                    field.name.as_str(),
                    SchemaGraph {
                        defs: reachable_defs(&self.tool.schema, &field.type_),
                        root: field.type_.clone(),
                    },
                )
            })
            .collect::<Vec<_>>();
        record_schema_from_field_graphs(graphs.iter().map(|(name, graph)| (*name, graph)))
            .map_err(|e| anyhow!("failed to build tool input record schema: {e}"))
    }
}

pub(super) fn synthetic_agent_type(
    plan: &ToolPlan,
    tool_name: &str,
) -> anyhow::Result<AgentTypeSchema> {
    let tool = &plan.tool;
    let root_doc = tool
        .commands
        .nodes
        .first()
        .map(|n| n.doc.summary.clone())
        .unwrap_or_default();
    let mut methods = Vec::new();
    for (index, node) in tool.commands.nodes.iter().enumerate() {
        let Some(body) = &node.body else { continue };
        let path = plan.reachable_path(index)?;
        let method_name = if index == 0 {
            tool_name.to_string()
        } else {
            path[1..].join("-")
        };
        let fields = tool
            .canonical_input_fields(index)
            .into_iter()
            .map(|field| NamedField::user_supplied(field.name, field.type_));
        methods.push(AgentMethodSchema {
            name: method_name.clone(),
            description: node.doc.summary.clone(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(fields),
            output_schema: body
                .result
                .as_ref()
                .map(|result| OutputSchema::Single(Box::new(result.type_.clone())))
                .unwrap_or(OutputSchema::Unit),
            http_endpoint: vec![],
            read_only: None,
        });
        if !body.errors.is_empty() {
            methods.push(AgentMethodSchema {
                name: format!("{method_name}-errors"),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters(body.errors.iter().filter_map(|case| {
                    case.payload
                        .clone()
                        .map(|payload| NamedField::user_supplied(case.name.clone(), payload))
                })),
                output_schema: OutputSchema::Unit,
                http_endpoint: vec![],
                read_only: None,
            });
        }
    }
    Ok(AgentTypeSchema {
        kind: golem_common::schema::agent::AgentTypeKind::Regular,
        type_name: AgentTypeName(tool_name.to_upper_camel_case()),
        description: root_doc,
        source_language: String::new(),
        schema: tool.schema.clone(),
        constructor: AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
        },
        methods,
        dependencies: vec![],
        mode: AgentMode::Ephemeral,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: None,
    })
}

fn global_surfaces(tool: &Tool, command_index: usize) -> Vec<CanonicalSurfaceRef> {
    tool.canonical_input_surfaces(command_index)
        .into_iter()
        .filter(|surface| {
            matches!(
                surface,
                CanonicalSurfaceRef::GlobalOption { .. } | CanonicalSurfaceRef::GlobalFlag { .. }
            )
        })
        .collect()
}

pub(crate) fn command_path(tool: &Tool, command_index: usize) -> anyhow::Result<Vec<String>> {
    fn visit(nodes: &[CommandNode], current: usize, target: usize, path: &mut Vec<String>) -> bool {
        path.push(nodes[current].name.clone());
        if current == target {
            return true;
        }
        for child in &nodes[current].subcommands {
            if let Some(child) = child.as_usize()
                && child < nodes.len()
                && visit(nodes, child, target, path)
            {
                return true;
            }
        }
        path.pop();
        false
    }
    let mut path = Vec::new();
    if !tool.commands.nodes.is_empty() && visit(&tool.commands.nodes, 0, command_index, &mut path) {
        Ok(path)
    } else {
        bail!("command node {command_index} is not reachable from root")
    }
}

pub(super) fn idx_to_usize(index: CommandIndex) -> anyhow::Result<usize> {
    index
        .as_usize()
        .ok_or_else(|| anyhow!("negative command index {}", index.0))
}

fn field_names(field: &CanonicalInputField) -> Vec<String> {
    std::iter::once(field.name.clone())
        .chain(field.aliases.iter().cloned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_gen::tool_test_fixture::{body, grep_tool, node};
    use test_r::test;

    #[test]
    fn presented_paths_and_fields_keep_command_indices_and_record_order() {
        let mut tool = grep_tool();
        let mut group = node("edit");
        group.body = Some(body());
        group.subcommands = vec![CommandIndex(1)];
        tool.commands.nodes[0].subcommands = vec![CommandIndex(2)];
        tool.commands.nodes.push(group);
        let plan = ToolPlan::new(tool, "invalid child").unwrap();
        assert_eq!(
            plan.preorder().map(|(i, _, _)| i).collect::<Vec<_>>(),
            [0, 2, 1]
        );
        assert_eq!(plan.path(0), ["grep"]);
        assert_eq!(plan.path(1), ["grep", "edit", "replace"]);
        assert_eq!(plan.commands[1].parent, Some(2));
        for i in [0, 2, 1] {
            let resolve = |s| {
                plan.tool
                    .canonical_field_for_surface(i, s)
                    .context("missing surface")
            };
            let fields = plan.leaf_fields(i, resolve).unwrap();
            assert_eq!(fields.supplied.len(), if i == 0 { 0 } else { 2 });
            if i == 2 {
                assert_eq!(plan.accessor_fields(i, resolve).unwrap(), fields.supplied);
                assert!(fields.remaining.is_empty());
            }
            let record = plan.record_schema(&fields).unwrap();
            assert_eq!(record, plan.tool.canonical_input_record_schema(i).unwrap());
            assert_eq!(record.defs, plan.tool.schema.defs);
        }
    }

    #[test]
    fn supplied_global_suppresses_local_with_only_an_alias_in_common() {
        let mut tool = grep_tool();
        let root = &mut tool.commands.nodes[0];
        root.globals.options[0].aliases.push("shared".into());
        let mut local = root.body.as_ref().unwrap().options[0].clone();
        local.aliases.push("shared".into());
        root.subcommands = vec![CommandIndex(2)];
        tool.commands.nodes[1]
            .body
            .as_mut()
            .unwrap()
            .options
            .push(local);
        let mut group = node("edit");
        group.subcommands = vec![CommandIndex(1)];
        tool.commands.nodes.push(group);
        let plan = ToolPlan::new(tool, "invalid child").unwrap();
        let fields = plan
            .leaf_fields(1, |s| {
                plan.tool
                    .canonical_field_for_surface(1, s)
                    .context("missing surface")
            })
            .unwrap();
        assert_eq!(
            fields
                .supplied
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            ["color", "case-sensitive"]
        );
        assert_eq!(
            fields
                .remaining
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            ["pattern", "replacement"]
        );
    }
}
