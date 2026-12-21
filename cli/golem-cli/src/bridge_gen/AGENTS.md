# Bridge generators

- Compute language-independent method facts in `agent_plan::AgentPlan`, before a target renames or filters methods. Match methods by schema declaration order. For stream detection, follow references in the owning schema graph.
- Use `tool_common::ToolPlan` for command traversal, paths and inherited inputs. Keep the original command index for references. A presented path can differ from the RPC lookup name.
- Keep identifier escaping, type spelling and emitted syntax in the language generator. When a shared rule changes, test the rule in the plan and check the affected generators with `cargo test -p golem-cli --lib -- bridge_gen:: --report-time`.
