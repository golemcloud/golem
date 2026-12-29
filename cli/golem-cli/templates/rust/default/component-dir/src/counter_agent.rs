use golem_rust::{agent_definition, agent_implementation, endpoint};
use std::cell::Cell;

#[agent_definition(mount = "/counters/{name}")]
pub trait CounterAgent {
    // The agent constructor, it's parameters identify the agent
    fn new(name: String) -> Self;

    #[endpoint(post = "/increment")]
    fn increment(&self) -> u32;

    #[endpoint(get = "/value")]
    fn value(&self) -> u32;

    #[endpoint(post = "/add")]
    fn add(&self, by: u32) -> u32;

    #[endpoint(post = "/reset")]
    fn reset(&self);
}

struct CounterImpl {
    _name: String,
    count: Cell<u32>,
}

#[agent_implementation]
impl CounterAgent for CounterImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            count: Cell::new(0),
        }
    }

    fn increment(&self) -> u32 {
        self.add(1)
    }

    fn value(&self) -> u32 {
        self.count.get()
    }

    fn add(&self, by: u32) -> u32 {
        self.count.set(self.count.get() + by);
        self.count.get()
    }

    fn reset(&self) {
        self.count.set(0);
    }
}
