use golem_rust::{agent_definition, agent_implementation};

#[agent_definition(serial = false)]
trait SharedAgent {
    fn new() -> Self;

    fn get_value(&self) -> u32;

    fn increment(&mut self) -> u32;
}

struct SharedAgentImpl {
    value: u32,
}

#[agent_implementation]
impl SharedAgent for SharedAgentImpl {
    fn new() -> Self {
        Self { value: 0 }
    }

    fn get_value(&self) -> u32 {
        self.value
    }

    fn increment(&mut self) -> u32 {
        self.value += 1;
        self.value
    }
}

fn main() {}
