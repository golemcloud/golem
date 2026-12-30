// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

pub mod effect_external;
pub mod effect_guest;
pub mod effect_tool;

use crate::bridge_gen::parameter_naming::ParameterNaming;

pub(crate) fn effect_stream_alias(agent_name: &str) -> String {
    let mut naming = ParameterNaming::new();
    naming.reserve(agent_name);
    naming.fresh("EffectStream")
}

pub(crate) fn effect_result_alias(agent_name: &str) -> String {
    let mut naming = ParameterNaming::new();
    naming.reserve(agent_name);
    naming.fresh("EffectResult")
}

/// Maps TypeScript SDK stream references to Effect's native stream type.
pub(crate) fn effect_type_reference(source: &str, stream_alias: &str) -> String {
    const SOURCE: &str = "base.AgentStream<";
    let mut result = String::with_capacity(source.len());
    let mut remaining = source;
    while let Some(start) = remaining.find(SOURCE) {
        result.push_str(&remaining[..start]);
        result.push_str(stream_alias);
        result.push_str(".Stream<");
        remaining = &remaining[start + SOURCE.len()..];
        let mut depth = 1;
        let mut end = None;
        for (index, ch) in remaining.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(index);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            result.push_str(remaining);
            return result;
        };
        result.push_str(&effect_type_reference(&remaining[..end], stream_alias));
        result.push_str(", unknown>");
        remaining = &remaining[end + 1..];
    }
    result.push_str(remaining);
    result
}

#[cfg(test)]
fn identity_test_schema(method_names: &[&str]) -> golem_common::schema::agent::AgentTypeSchema {
    use golem_common::model::agent::{AgentMode, AgentTypeName, Snapshotting};
    use golem_common::schema::{
        AgentConstructorSchema, AgentMethodSchema, AgentTypeSchema, InputSchema, OutputSchema,
        SchemaGraph, SchemaType,
    };
    use golem_schema::Empty;

    AgentTypeSchema {
        kind: golem_common::schema::agent::AgentTypeKind::Regular,
        type_name: AgentTypeName("UserAgentTool".into()),
        description: String::new(),
        source_language: "effect".into(),
        schema: SchemaGraph {
            defs: vec![],
            root: SchemaType::record(vec![]),
        },
        constructor: AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![]),
        },
        methods: method_names
            .iter()
            .map(|name| AgentMethodSchema {
                name: (*name).into(),
                description: String::new(),
                prompt_hint: None,
                input_schema: InputSchema::parameters(vec![]),
                output_schema: OutputSchema::Unit,
                http_endpoint: vec![],
                read_only: None,
            })
            .collect(),
        dependencies: vec![],
        mode: AgentMode::Durable,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: None,
    }
}
