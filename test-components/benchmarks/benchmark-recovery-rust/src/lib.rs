use golem_rust::agentic::{DirectAgentInput, SnapshotRestoreContext};
use golem_rust::{agent_definition, agent_implementation};

const STATE_FILE: &str = "/recovery-state.bin";

struct RecoveryState {
    turn: u32,
    bytes: Vec<u8>,
}

impl RecoveryState {
    fn new() -> Self {
        Self {
            turn: 0,
            bytes: Vec::new(),
        }
    }

    fn seed(&mut self, size: u32, file_backed: bool) -> Result<(), String> {
        // Use a fixed xorshift sequence so large payloads do not collapse under compression.
        let mut word = 0x6d2b_79f5u32;
        let bytes: Vec<_> = (0..size)
            .map(|_| {
                word ^= word << 13;
                word ^= word >> 17;
                word ^= word << 5;
                word as u8
            })
            .collect();
        if file_backed {
            std::fs::write(STATE_FILE, bytes).map_err(|err| err.to_string())?;
        } else {
            self.bytes = bytes;
        }
        self.turn = 0;
        Ok(())
    }

    fn advance(&mut self) -> u32 {
        self.turn += 1;
        self.turn
    }

    fn checksum(&self, file_backed: bool) -> Result<u32, String> {
        let file_bytes;
        let bytes = if file_backed {
            file_bytes = std::fs::read(STATE_FILE).map_err(|err| err.to_string())?;
            &file_bytes
        } else {
            &self.bytes
        };
        Ok(bytes
            .iter()
            .chain(&self.turn.to_le_bytes())
            .fold(0x811c_9dc5u32, |hash, byte| {
                (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
            }))
    }

    fn save(&self) -> Vec<u8> {
        let mut snapshot = Vec::with_capacity(4 + self.bytes.len());
        snapshot.extend(self.turn.to_le_bytes());
        snapshot.extend_from_slice(&self.bytes);
        snapshot
    }

    fn load(mut snapshot: Vec<u8>) -> Result<Self, String> {
        let turn = snapshot
            .first_chunk::<4>()
            .copied()
            .map(u32::from_le_bytes)
            .ok_or_else(|| "Missing recovery turn in snapshot".to_string())?;
        let bytes = snapshot.split_off(4);
        Ok(Self { turn, bytes })
    }
}

macro_rules! recovery_agent {
    ($agent:ident, $implementation:ident, $policy:tt, $file_backed:literal) => {
        #[agent_definition(serial = true, snapshotting = $policy)]
        trait $agent {
            fn new(name: String) -> Self;
            fn seed(&mut self, size: u32) -> Result<(), String>;
            fn advance(&mut self) -> u32;
            fn probe(&self) -> u32;
            fn checksum(&self) -> Result<u32, String>;
            fn deployment_marker(&self) -> String;
        }

        struct $implementation(RecoveryState);

        #[agent_implementation]
        impl $agent for $implementation {
            fn new(_name: String) -> Self {
                Self(RecoveryState::new())
            }

            fn seed(&mut self, size: u32) -> Result<(), String> {
                self.0.seed(size, $file_backed)
            }

            fn advance(&mut self) -> u32 {
                self.0.advance()
            }

            // Recovery timing excludes hashing or re-reading the state payload.
            fn probe(&self) -> u32 {
                self.0.turn
            }

            fn checksum(&self) -> Result<u32, String> {
                self.0.checksum($file_backed)
            }

            fn deployment_marker(&self) -> String {
                std::env::var("BENCHMARK_DEPLOYMENT_MARKER").unwrap_or_default()
            }

            async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
                Ok(self.0.save())
            }

            async fn load_snapshot(
                bytes: Vec<u8>,
                context: SnapshotRestoreContext,
            ) -> Result<Self, String> {
                let mut parameters =
                    DirectAgentInput::new(context.parameters).map_err(|err| err.to_string())?;
                parameters.take::<String>().map_err(|err| err.to_string())?;
                parameters.finish().map_err(|err| err.to_string())?;
                RecoveryState::load(bytes).map(Self)
            }
        }
    };
}

recovery_agent!(RustReplayAgent, RustReplayAgentImpl, "disabled", false);
recovery_agent!(RustSnapshotAgent, RustSnapshotAgentImpl, "every(10)", false);
recovery_agent!(
    RustFilesystemSnapshotAgent,
    RustFilesystemSnapshotAgentImpl,
    "every(10)",
    true
);
