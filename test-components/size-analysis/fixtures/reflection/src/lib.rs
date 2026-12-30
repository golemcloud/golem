use golem_rust::{agent_definition, agent_implementation};

#[agent_definition(serial = true)]
trait Reflection {
    fn new() -> Self;
    async fn has_agent_type(&self, name: String) -> bool;
}

struct ReflectionImpl;

#[agent_implementation]
impl Reflection for ReflectionImpl {
    fn new() -> Self {
        Self
    }

    #[inline(never)]
    async fn has_agent_type(&self, name: String) -> bool {
        golem_rust::golem_agentic::golem::agent::host::get_agent_type(name).await.is_some()
    }
}
