use golem_rust::agent_definition;

#[agent_definition]
trait Counter {
    fn new() -> Self;
    fn increment(&mut self) -> u32;
}

fn main() {}
