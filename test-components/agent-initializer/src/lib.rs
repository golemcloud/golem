//! A component whose core initializer differs by revision, for the never-live tests. The base
//! revision's initializer reads the agent's environment. The `key-value` variant, chosen by
//! `INITIALIZER_VARIANT` at compile time, is a later revision that does the same read and then
//! reads the key `PEER_PORT` of the bucket `snapshot-load`, a remote read.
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
        "key-value" => read_key(&port),
        _ => {}
    }
}

/// The core `_initialize` of the `start-function` feature: it runs the constructors, and with
/// them the initializer's environment read, in the start function of the component, at
/// instantiation. Without it, the constructors run at the first export call.
#[cfg(feature = "start-function")]
#[unsafe(no_mangle)]
pub extern "C" fn _initialize() {
    wit_bindgen::rt::run_ctors_once();
}

/// Reads the key `key` of the bucket `snapshot-load` with a synchronous key-value call.
fn read_key(key: &str) {
    use golem_rust::bindings::wasi::keyvalue::eventual::{Bucket, get};
    if let Ok(bucket) = Bucket::open_bucket("snapshot-load") {
        let _ = get(&bucket, key);
    }
}

#[agent_definition]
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
