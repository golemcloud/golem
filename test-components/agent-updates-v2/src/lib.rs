use golem_rust::agentic::Config;
use golem_rust::wasip3::http::{client, types};
use golem_rust::wasip3::{wit_future, wit_stream};
use golem_rust::{ConfigSchema, agent_definition, agent_implementation, description};

mod overlap_flip;
mod sse_rename;
mod wallet_replay;

#[derive(ConfigSchema)]
pub struct WalletReplayConfig {
    #[config_schema(secret)]
    pub probe: golem_rust::agentic::Secret<Option<String>>,
    pub control: Option<String>,
}

#[derive(ConfigSchema)]
pub struct CounterAgentConfig {
    pub var1: String,
    pub var2: Option<String>,
}

#[agent_definition(serial = true)]
#[description("Counter agent V2")]
pub trait CounterAgent {
    // CHANGE from v1: 'name: String' replaced with a 'name: u64'
    fn new(name: u64, #[agent_config] _config: Config<CounterAgentConfig>) -> Self;

    fn increment(&mut self) -> u32;
    fn decrement(&mut self) -> Option<u32>;
}

struct CounterImpl {
    _id: u64,
    count: u32,
}

#[agent_implementation]
impl CounterAgent for CounterImpl {
    fn new(name: u64, #[agent_config] _config: Config<CounterAgentConfig>) -> Self {
        Self {
            _id: name,
            count: 0,
        }
    }

    fn increment(&mut self) -> u32 {
        self.count += 1;
        self.count
    }

    fn decrement(&mut self) -> Option<u32> {
        if self.count > 0 {
            self.count -= 1;
            Some(self.count)
        } else {
            None
        }
    }
}

#[agent_definition(serial = true)]
pub trait NewCaller {
    fn new() -> Self;
    async fn call(&self, name: u64) -> u32;
}

struct NewCallerImpl {}

#[agent_implementation]
impl NewCaller for NewCallerImpl {
    fn new() -> Self {
        Self {}
    }

    async fn call(&self, name: u64) -> u32 {
        let mut client = CounterAgentClient::upsert(name).await;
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
    fn f4(&self) -> u64;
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
            println!("Current count: {}", current);
            golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                speed_ms.saturating_mul(1_000_000),
            )
            .await;
        }

        println!("Finished to count...");

        self.last = current / 2;
        self.last
    }

    async fn http_write(&self, scenario: u8) -> u16 {
        let port = std::env::var("PORT").unwrap();
        let chunks = if scenario == 0 {
            vec![b"ab".to_vec(), b"cd".to_vec()]
        } else {
            vec![b"abcd".to_vec()]
        };
        send_http_post(&port, "/writes", chunks)
            .await
            .unwrap()
            .get_status_code()
    }

    fn f2(&self) -> u64 {
        self.last
    }

    fn f3(&self) -> u64 {
        std::env::args().collect::<Vec<_>>().len() as u64
            + std::env::vars().collect::<Vec<_>>().len() as u64
    }

    fn f4(&self) -> u64 {
        11
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        if bytes.len() >= 8 {
            Ok(Self {
                last: u64::from_be_bytes(bytes[..8].try_into().unwrap()),
            })
        } else {
            Err("Invalid snapshot - not enough bytes to read u64".to_string())
        }
    }

    // The agent environment variable `SAVE_SNAPSHOT` steers the save: `exit` exits the guest.
    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        if std::env::var("SAVE_SNAPSHOT").as_deref() == Ok("exit") {
            std::process::exit(1);
        }
        let mut result = Vec::new();
        result.extend_from_slice(&self.last.to_be_bytes());
        Ok(result)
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
    fn revision_two_only(&self) -> u32;
    fn revision_cache_probe(&mut self) -> u32;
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
        self.accumulated_value += 2;
        2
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
        let _ = golem_rust::wasip3::random::random::get_random_u64();
        7
    }

    fn suffix_trap(&self) -> u32 {
        panic!("target suffix trap")
    }

    fn suffix_exit(&self) -> u32 {
        std::process::exit(1)
    }

    fn accumulated_value(&self) -> u32 {
        self.accumulated_value
    }

    fn write_file(&mut self, path: String, content: String) {
        std::fs::write(&path, content).expect("the agent writes the file");
    }

    fn read_file(&self, path: String) -> Option<String> {
        std::fs::read_to_string(&path).ok()
    }

    fn revision_two_only(&self) -> u32 {
        2
    }

    fn revision_cache_probe(&mut self) -> u32 {
        self.accumulated_value += 1;
        self.accumulated_value
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        let mut bytes = vec![2];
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
        Ok(vec![2; 128 * 1024])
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

/// An agent with `serial = false` whose snapshot holds its total.
#[agent_definition(serial = false)]
pub trait SharedUpdateTest {
    fn new() -> Self;
    fn add(&self, amount: u64) -> u64;
    fn total(&self) -> u64;
}

struct SharedUpdateTestImpl {
    total: std::cell::Cell<u64>,
}

#[agent_implementation]
impl SharedUpdateTest for SharedUpdateTestImpl {
    fn new() -> Self {
        Self {
            total: std::cell::Cell::new(0),
        }
    }

    fn add(&self, amount: u64) -> u64 {
        self.total.set(self.total.get() + amount);
        self.total.get()
    }

    fn total(&self) -> u64 {
        self.total.get()
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        Ok(self.total.get().to_be_bytes().to_vec())
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        let total = u64::from_be_bytes(bytes.try_into().map_err(|_| "invalid snapshot")?);
        Ok(Self {
            total: std::cell::Cell::new(total),
        })
    }
}
