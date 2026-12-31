use golem_rust::agentic::Config;
use golem_rust::wasip3::http::{client, types};
use golem_rust::wasip3::{wit_future, wit_stream};
use golem_rust::{ConfigSchema, agent_definition, agent_implementation, description, read_only};

mod overlap_flip;
mod sse_rename;
mod wallet_replay;

#[derive(ConfigSchema)]
pub struct WalletReplayConfig {
    pub probe: Option<String>,
    pub control: Option<String>,
}

#[derive(ConfigSchema)]
pub struct CounterAgentConfig {
    pub var1: String,
    pub var2: Option<String>,
}

#[agent_definition(serial = true)]
#[description("Counter agent V1")]
pub trait CounterAgent {
    // The agent constructor, it's parameters identify the agent
    fn new(name: String, #[agent_config] _config: Config<CounterAgentConfig>) -> Self;

    fn increment(&mut self) -> u32;
}

struct CounterImpl {
    _name: String,
    count: u32,
}

#[agent_implementation]
impl CounterAgent for CounterImpl {
    fn new(name: String, #[agent_config] _config: Config<CounterAgentConfig>) -> Self {
        Self {
            _name: name,
            count: 0,
        }
    }

    fn increment(&mut self) -> u32 {
        self.count += 1;
        self.count
    }
}

#[agent_definition(serial = true)]
pub trait Caller {
    fn new() -> Self;
    async fn call(&self, agent_id: golem_rust::AgentId) -> u32;
}

struct CallerImpl {}

#[agent_implementation]
impl Caller for CallerImpl {
    fn new() -> Self {
        Self {}
    }

    async fn call(&self, agent_id: golem_rust::AgentId) -> u32 {
        let mut client = CounterAgentClient::get_by_id(&agent_id)
            .await
            .expect("counter must exist");
        client.increment().await
    }
}

#[agent_definition(serial = true)]
pub trait UpdateTest {
    fn new() -> Self;
    async fn f1(&mut self, speed_ms: u64) -> u64;
    async fn http_write(&self, scenario: u8) -> u16;
    fn f2(&self) -> u64;
    fn f3(&self) -> u64;
}

struct UpdateTestImpl {
    last: u64,
}

#[agent_implementation]
impl UpdateTest for UpdateTestImpl {
    fn new() -> Self {
        Self { last: 0 }
    }

    async fn f1(&mut self, speed_ms: u64) -> u64 {
        let mut current = self.last;

        println!("Starting to count...");

        for _ in 0..30 {
            current += 10;
            report_f1(current).await;
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                speed_ms.saturating_mul(1_000_000),
            )
            .await;
        }

        self.last = current; // In v2, we replace this to current/2
        current
    }

    async fn http_write(&self, scenario: u8) -> u16 {
        let port = std::env::var("PORT").unwrap();
        let chunks = if scenario == 1 {
            Vec::new()
        } else {
            vec![b"abcd".to_vec()]
        };
        send_http_post(&port, "/writes", chunks)
            .await
            .unwrap()
            .get_status_code()
    }

    fn f2(&self) -> u64 {
        let mut buf = [0u8; 8];
        let bytes = golem_rust::wasip3::random::random::get_random_bytes(buf.len() as u64);
        buf.copy_from_slice(&bytes);
        u64::from_le_bytes(buf)
    }

    fn f3(&self) -> u64 {
        std::env::args().collect::<Vec<_>>().len() as u64
            + std::env::vars().collect::<Vec<_>>().len() as u64
    }
}

#[agent_definition(serial = true)]
pub trait RevisionEnvAgent {
    fn new() -> Self;
    fn get_revision_from_env_var(&self) -> String;
}

struct RevisionEnvAgentImpl;

#[agent_implementation]
impl RevisionEnvAgent for RevisionEnvAgentImpl {
    fn new() -> Self {
        Self
    }

    fn get_revision_from_env_var(&self) -> String {
        std::env::var("GOLEM_COMPONENT_REVISION").unwrap_or_default()
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }

    async fn load_snapshot(
        _bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        Ok(Self)
    }
}

#[agent_definition(serial = true, snapshotting = "enabled")]
pub trait SnapshotUpdateTest {
    fn new() -> Self;
    fn loaded_snapshot_revision(&self) -> u32;
    fn replay_revision(&self) -> u32;
    fn pre_snapshot_value(&mut self) -> u32;
    fn stable_value(&mut self) -> u32;
    async fn blocking_stable(&mut self, value: u64) -> u32;
    fn suffix_host_value(&self) -> u32;
    fn suffix_trap(&self) -> u32;
    fn suffix_exit(&self) -> u32;
    fn accumulated_value(&self) -> u32;
    fn revision_one_only(&self) -> u32;
    #[read_only]
    fn revision_cache_probe(&self) -> u32;
    fn write_file(&mut self, path: String, content: String);
    fn read_file(&self, path: String) -> Option<String>;
}

struct SnapshotUpdateTestImpl {
    loaded_snapshot_revision: u32,
    replay_revision: u32,
    accumulated_value: u32,
}

#[agent_implementation]
impl SnapshotUpdateTest for SnapshotUpdateTestImpl {
    fn new() -> Self {
        Self {
            loaded_snapshot_revision: 0,
            replay_revision: std::env::var("GOLEM_COMPONENT_REVISION")
                .ok()
                .and_then(|revision| revision.parse().ok())
                .unwrap_or_default(),
            accumulated_value: 0,
        }
    }

    fn loaded_snapshot_revision(&self) -> u32 {
        self.loaded_snapshot_revision
    }

    fn replay_revision(&self) -> u32 {
        self.replay_revision
    }

    fn pre_snapshot_value(&mut self) -> u32 {
        self.accumulated_value += 1;
        1
    }

    fn stable_value(&mut self) -> u32 {
        self.accumulated_value += 10;
        7
    }

    async fn blocking_stable(&mut self, value: u64) -> u32 {
        report_f1(value).await;
        let mut state = value;
        for _ in 0..20_000_000 {
            state = std::hint::black_box(state.wrapping_mul(6364136223846793005).wrapping_add(1));
        }
        std::hint::black_box(state);
        self.accumulated_value += 100;
        self.accumulated_value
    }

    fn suffix_host_value(&self) -> u32 {
        let _ = golem_rust::wasip3::random::random::get_random_bytes(1);
        7
    }

    fn suffix_trap(&self) -> u32 {
        7
    }

    fn suffix_exit(&self) -> u32 {
        7
    }

    fn accumulated_value(&self) -> u32 {
        self.accumulated_value
    }

    fn revision_one_only(&self) -> u32 {
        1
    }

    fn revision_cache_probe(&self) -> u32 {
        self.accumulated_value
    }

    fn write_file(&mut self, path: String, content: String) {
        std::fs::write(&path, content).expect("the agent writes the file");
    }

    fn read_file(&self, path: String) -> Option<String> {
        std::fs::read_to_string(&path).ok()
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        let mut bytes = vec![1];
        bytes.extend_from_slice(&self.accumulated_value.to_le_bytes());
        Ok(bytes)
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        let loaded_snapshot_revision = bytes
            .first()
            .copied()
            .map(u32::from)
            .ok_or_else(|| "Missing snapshot revision".to_string())?;
        let accumulated_value = bytes
            .get(1..5)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
            .unwrap_or_default();
        Ok(Self {
            loaded_snapshot_revision,
            replay_revision: std::env::var("GOLEM_COMPONENT_REVISION")
                .ok()
                .and_then(|revision| revision.parse().ok())
                .unwrap_or_default(),
            accumulated_value,
        })
    }
}

/// `SnapshotUpdateTest` with a snapshot larger than the executor's default
/// `max_payload_size`, so it is stored outside the oplog and read back through a
/// download. Only the first byte carries information.
#[agent_definition(snapshotting = "enabled", serial = true)]
pub trait ExternalSnapshotUpdateTest {
    fn new() -> Self;
    fn loaded_snapshot_revision(&self) -> u32;
}

struct ExternalSnapshotUpdateTestImpl {
    loaded_snapshot_revision: u32,
}

#[agent_implementation]
impl ExternalSnapshotUpdateTest for ExternalSnapshotUpdateTestImpl {
    fn new() -> Self {
        Self {
            loaded_snapshot_revision: 0,
        }
    }

    fn loaded_snapshot_revision(&self) -> u32 {
        self.loaded_snapshot_revision
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        Ok(vec![1; 128 * 1024])
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        let loaded_snapshot_revision = bytes
            .first()
            .copied()
            .map(u32::from)
            .ok_or_else(|| "Missing snapshot revision".to_string())?;
        Ok(Self {
            loaded_snapshot_revision,
        })
    }
}

async fn report_f1(current: u64) {
    let port = std::env::var("PORT").unwrap_or("9999".to_string());

    println!("Sending POST http://localhost:{port}/f1");

    let response = send_http_post(&port, "/f1", vec![current.to_string().into_bytes()])
        .await
        .expect("Request failed");

    let status = response.get_status_code();

    drop(response);

    println!("Received {status}");
}

async fn send_http_post(
    port: &str,
    path_with_query: &str,
    chunks: Vec<Vec<u8>>,
) -> Result<types::Response, types::ErrorCode> {
    let headers = types::Fields::new();

    let (mut body_tx, body_rx) = wit_stream::new();
    let (trailers_tx, trailers_rx) = wit_future::new(|| Ok(None));

    let (request, transmit) = types::Request::new(headers, Some(body_rx), trailers_rx, None);
    request.set_method(&types::Method::Post).unwrap();
    request.set_scheme(Some(&types::Scheme::Http)).unwrap();
    request
        .set_authority(Some(&format!("localhost:{port}")))
        .unwrap();
    request.set_path_with_query(Some(path_with_query)).unwrap();

    let (send_result, transmit_result, ()) = futures::join!(
        async { client::send(request).await },
        async { transmit.await },
        async {
            for chunk in chunks {
                let remaining = body_tx.write_all(chunk).await;
                assert!(remaining.is_empty());
            }
            let _ = trailers_tx.write(Ok(None)).await;
            drop(body_tx);
        }
    );

    let response = send_result?;
    transmit_result?;
    Ok(response)
}
