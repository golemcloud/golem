use crate::readonly::agent::ReadonlyAgentClient;
use golem_rust::{agent_definition, agent_implementation, create_promise};

/// An agent whose save hook makes the side effect that `mode` names: "write" creates a promise,
/// "http" sends a GET request to the URL `peer`, and "rpc" increments the `ReadonlyAgent` whose
/// key is `peer`. The executor runs the save hook read-only, so it must refuse each of them.
/// Before the side effect, the save hook writes `stderr_lines` lines of stderr.
#[agent_definition(serial = true, snapshotting = "enabled")]
pub trait SnapshotSaveProbe {
    fn new(mode: String, peer: String, stderr_lines: u32) -> Self;

    fn increment(&mut self) -> u64;

    fn get(&self) -> u64;
}

struct SnapshotSaveProbeImpl {
    value: u64,
    mode: String,
    peer: String,
    stderr_lines: u32,
}

#[agent_implementation]
impl SnapshotSaveProbe for SnapshotSaveProbeImpl {
    fn new(mode: String, peer: String, stderr_lines: u32) -> Self {
        Self {
            value: 0,
            mode,
            peer,
            stderr_lines,
        }
    }

    fn increment(&mut self) -> u64 {
        self.value += 1;
        self.value
    }

    fn get(&self) -> u64 {
        self.value
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        for line in 0..self.stderr_lines {
            eprintln!("periodic snapshot save stderr {line}");
        }
        match self.mode.as_str() {
            "write" => {
                let _ = create_promise().await;
            }
            "http" => {
                let _ = wasi_fetch::Client::new().get(&self.peer).send().await;
            }
            "rpc" => {
                let _ = ReadonlyAgentClient::upsert(self.peer.clone())
                    .await
                    .increment()
                    .await;
            }
            other => return Err(format!("unsupported snapshot save mode: {other}")),
        }
        Ok(self.value.to_be_bytes().to_vec())
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        let bytes: [u8; 8] = bytes
            .try_into()
            .map_err(|bytes: Vec<u8>| format!("invalid snapshot size: {}", bytes.len()))?;
        let mut parameters = golem_rust::agentic::DirectAgentInput::new(context.parameters)
            .map_err(|e| e.to_string())?;
        let mode = parameters.take::<String>().map_err(|e| e.to_string())?;
        let peer = parameters.take::<String>().map_err(|e| e.to_string())?;
        let stderr_lines = parameters.take::<u32>().map_err(|e| e.to_string())?;
        parameters.finish().map_err(|e| e.to_string())?;
        Ok(Self {
            value: u64::from_be_bytes(bytes),
            mode,
            peer,
            stderr_lines,
        })
    }
}

/// An agent whose save hook writes `stderr_lines` lines of stderr and panics once its value
/// reaches 2, and whose load hook panics for any value from 1. The restart after the failed save
/// therefore rejects the snapshot of value 1 before it replays the second increment.
#[agent_definition(serial = true, snapshotting = "enabled")]
pub trait FailedSaveRecoveryProbe {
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
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        let bytes: [u8; 12] = bytes
            .try_into()
            .map_err(|bytes: Vec<u8>| format!("invalid snapshot size: {}", bytes.len()))?;
        let value = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        if value >= 1 {
            panic!("snapshot load refused");
        }
        Ok(Self {
            value,
            stderr_lines: u32::from_be_bytes(bytes[8..].try_into().unwrap()),
        })
    }
}
