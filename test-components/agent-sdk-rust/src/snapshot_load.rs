use crate::readonly::agent::ReadonlyAgentClient;
use golem_rust::agentic::{Config, SnapshotRestoreContext};
use golem_rust::{ConfigSchema, agent_definition, agent_implementation, create_promise};
use serde::Serialize;
use std::sync::atomic::{AtomicU32, Ordering};

static CONSTRUCTOR_CALLS: AtomicU32 = AtomicU32::new(0);
static LOAD_CALLS: AtomicU32 = AtomicU32::new(0);

#[agent_definition(snapshotting = "enabled")]
trait SnapshotSaveFailure {
    fn new() -> Self;
    fn increment(&mut self) -> u32;
}

struct SnapshotSaveFailureImpl {
    count: u32,
}

#[agent_implementation]
impl SnapshotSaveFailure for SnapshotSaveFailureImpl {
    fn new() -> Self {
        Self { count: 0 }
    }

    fn increment(&mut self) -> u32 {
        self.count += 1;
        self.count
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        for line in 0..256 {
            eprintln!("snapshot save stderr line {line}");
        }
        eprintln!("snapshot save stderr detail");
        panic!("snapshot save exploded");
    }

    async fn load_snapshot(
        _bytes: Vec<u8>,
        _context: SnapshotRestoreContext,
    ) -> Result<Self, String> {
        Err("the failing save writes no snapshot".to_string())
    }
}

/// An agent whose save hook writes `stderr_lines` lines of stderr and panics once its value
/// reaches 2, and whose load hook attempts a write for any value from 1. The restart after the
/// failed save therefore rejects the snapshot of value 1 before it replays the second increment.
#[agent_definition(snapshotting = "enabled")]
trait FailedSaveRecoveryProbe {
    fn new(stderr_lines: u32) -> Self;
    fn increment(&mut self) -> u64;
}

struct FailedSaveRecoveryProbeImpl {
    value: u64,
    stderr_lines: u32,
}

#[agent_implementation]
impl FailedSaveRecoveryProbe for FailedSaveRecoveryProbeImpl {
    fn new(stderr_lines: u32) -> Self {
        Self {
            value: 0,
            stderr_lines,
        }
    }

    fn increment(&mut self) -> u64 {
        self.value += 1;
        self.value
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        if self.value >= 2 {
            for line in 0..self.stderr_lines {
                eprintln!("failed save stderr {line}");
            }
            panic!("failed save detail");
        }
        let mut bytes = self.value.to_be_bytes().to_vec();
        bytes.extend(self.stderr_lines.to_be_bytes());
        Ok(bytes)
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: SnapshotRestoreContext,
    ) -> Result<Self, String> {
        let bytes: [u8; 12] = bytes
            .try_into()
            .map_err(|bytes: Vec<u8>| format!("invalid snapshot size: {}", bytes.len()))?;
        let value = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        if value >= 1 {
            let _ = create_promise();
        }
        Ok(Self {
            value,
            stderr_lines: u32::from_be_bytes(bytes[8..].try_into().unwrap()),
        })
    }
}

#[derive(ConfigSchema)]
pub struct SnapshotLoadProbeConfig {
    pub marker: String,
}

#[agent_definition(snapshotting = "enabled")]
pub trait SnapshotLoadProbe {
    fn new(mode: String, #[agent_config] config: Config<SnapshotLoadProbeConfig>) -> Self;

    fn increment(&mut self) -> u64;

    fn status(&self) -> String;
}

struct SnapshotLoadProbeImpl {
    value: u64,
    loaded_value: Option<u64>,
    origin: &'static str,
    mode: String,
    principal: String,
    agent_type: String,
    phantom_id: Option<String>,
    config_marker: String,
    read_bytes: usize,
    constructor_calls_at_restore: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotLoadProbeStatus<'a> {
    value: u64,
    loaded_value: Option<u64>,
    origin: &'a str,
    mode: &'a str,
    principal: &'a str,
    agent_type: &'a str,
    phantom_id: &'a Option<String>,
    config_marker: &'a str,
    read_bytes: usize,
    constructor_calls_at_restore: u32,
    constructor_calls_now: u32,
    load_calls_now: u32,
}

#[agent_implementation]
impl SnapshotLoadProbe for SnapshotLoadProbeImpl {
    fn new(mode: String, #[agent_config] config: Config<SnapshotLoadProbeConfig>) -> Self {
        CONSTRUCTOR_CALLS.fetch_add(1, Ordering::SeqCst);
        Self {
            value: 0,
            loaded_value: None,
            origin: "initialized",
            mode,
            principal: "initialized".to_string(),
            agent_type: "SnapshotLoadProbe".to_string(),
            phantom_id: None,
            config_marker: config
                .get()
                .expect("config access should be allowed")
                .marker,
            read_bytes: 0,
            constructor_calls_at_restore: 0,
        }
    }

    fn increment(&mut self) -> u64 {
        self.value += 1;
        self.value
    }

    fn status(&self) -> String {
        serde_json::to_string(&SnapshotLoadProbeStatus {
            value: self.value,
            loaded_value: self.loaded_value,
            origin: self.origin,
            mode: &self.mode,
            principal: &self.principal,
            agent_type: &self.agent_type,
            phantom_id: &self.phantom_id,
            config_marker: &self.config_marker,
            read_bytes: self.read_bytes,
            constructor_calls_at_restore: self.constructor_calls_at_restore,
            constructor_calls_now: CONSTRUCTOR_CALLS.load(Ordering::SeqCst),
            load_calls_now: LOAD_CALLS.load(Ordering::SeqCst),
        })
        .expect("snapshot load probe status should serialize")
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        Ok(self.value.to_be_bytes().to_vec())
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        context: SnapshotRestoreContext,
    ) -> Result<Self, String> {
        LOAD_CALLS.fetch_add(1, Ordering::SeqCst);
        let constructor_calls_at_restore = CONSTRUCTOR_CALLS.load(Ordering::SeqCst);

        let bytes: [u8; 8] = bytes
            .try_into()
            .map_err(|bytes: Vec<u8>| format!("invalid snapshot size: {}", bytes.len()))?;
        let value = u64::from_be_bytes(bytes);

        let mut parameters = golem_rust::agentic::DirectAgentInput::new(context.parameters)
            .map_err(|e| e.to_string())?;
        let mode = parameters.take::<String>().map_err(|e| e.to_string())?;
        parameters.finish().map_err(|e| e.to_string())?;

        let config_marker = Config::<SnapshotLoadProbeConfig>::new()
            .get()
            .map_err(|error| format!("failed to read config: {error:?}"))?
            .marker;
        let read_bytes = golem_rust::wasip3::random::random::get_random_bytes(4).len();

        if value > 1 {
            match mode.as_str() {
                "read" => {}
                "write" => {
                    let _ = create_promise();
                }
                "http" => {
                    let _ = wasi_fetch::Client::new()
                        .get("http://127.0.0.1:1/")
                        .send()
                        .await;
                }
                "rpc" => {
                    let client =
                        ReadonlyAgentClient::get("snapshot-load-probe-rpc-target".to_string());
                    let _ = client.get_count().await;
                }
                other => return Err(format!("unsupported snapshot load mode: {other}")),
            }
        }

        Ok(Self {
            value,
            loaded_value: Some(value),
            origin: "restored",
            mode,
            principal: serde_json::to_string(&context.principal)
                .expect("principal should serialize"),
            agent_type: context.agent_type,
            phantom_id: context.phantom_id.map(|id| id.to_string()),
            config_marker,
            read_bytes,
            constructor_calls_at_restore,
        })
    }
}
