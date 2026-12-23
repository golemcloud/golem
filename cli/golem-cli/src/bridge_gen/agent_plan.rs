// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

use golem_common::schema::AgentTypeSchema;

/// Facts in schema declaration order, before any target projects method names.
/// Stream detection follows references in the owning graph. Compute it once,
/// even when a generator emits several surfaces for the same method.
pub(super) struct AgentPlan {
    pub methods: Vec<MethodPlan>,
    pub has_streams: bool,
}

pub(super) struct MethodPlan {
    pub uses_streams: bool,
    pub unit_input: bool,
}

impl AgentPlan {
    pub fn new(agent: &AgentTypeSchema) -> Self {
        let methods = agent
            .methods
            .iter()
            .map(|method| MethodPlan {
                uses_streams: method.uses_streams(&agent.schema),
                unit_input: method.input_schema.fields().is_empty(),
            })
            .collect::<Vec<_>>();
        Self {
            has_streams: methods.iter().any(|method| method.uses_streams),
            methods,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_gen::tool_common::{ToolPlan, synthetic_agent_type};
    use crate::bridge_gen::tool_test_fixture::grep_tool;
    use golem_common::schema::{InputSchema, OutputSchema, SchemaType};
    use test_r::test;

    #[test]
    fn stream_detection_follows_input_and_output_references_in_method_order() {
        let tool = ToolPlan::new(grep_tool(), |_| anyhow::anyhow!("invalid child")).unwrap();
        let mut agent = synthetic_agent_type(&tool, "grep").unwrap();
        assert!(!AgentPlan::new(&agent).has_streams);
        let def = &mut agent.schema.defs[0];
        def.body = SchemaType::stream(Some(SchemaType::string()));
        agent.methods[2].input_schema = InputSchema::parameters([]);
        agent.methods[2].output_schema =
            OutputSchema::Single(Box::new(SchemaType::ref_to(def.id.clone())));
        let plan = AgentPlan::new(&agent);
        assert!(plan.has_streams);
        assert_eq!(
            plan.methods
                .iter()
                .map(|m| (m.unit_input, m.uses_streams))
                .collect::<Vec<_>>(),
            [(false, true), (false, false), (true, true)]
        );
    }
}
