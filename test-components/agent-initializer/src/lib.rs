//! A component whose core initializer differs by revision, for the never-live tests. The base
//! revision's initializer reads the agent's environment. The `config` variant, chosen by
//! `INITIALIZER_VARIANT` at compile time, is a later revision that does the same read and then
//! reads an agent configuration key through the synchronous config API.
//!
//! The variant acts only in an agent that has `PEER_PORT`. The component analysis of an upload
//! runs the initializer without it, so every revision can be uploaded.

use golem_rust::{agent_definition, agent_implementation};

const VARIANT: Option<&str> = option_env!("INITIALIZER_VARIANT");

#[ctor::ctor]
fn initialize() {
    let Ok(port) = std::env::var("PEER_PORT") else {
        return;
    };
    match VARIANT.unwrap_or("base") {
        "config" => read_key(&port),
        _ => {}
    }
}

/// Reads an extra recorded input without suspending the core initializer.
fn read_key(key: &str) {
    let _ = golem_rust::bindings::wasi::config::store::get(key);
}

#[agent_definition(serial = true)]
pub trait Initialized {
    fn new(name: String) -> Self;
    fn increment(&mut self) -> u32;
}

pub struct InitializedImpl {
    count: u32,
}

#[agent_implementation]
impl Initialized for InitializedImpl {
    fn new(_name: String) -> Self {
        Self { count: 0 }
    }

    fn increment(&mut self) -> u32 {
        self.count += 1;
        self.count
    }
}
