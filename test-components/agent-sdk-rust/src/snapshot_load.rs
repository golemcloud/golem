use crate::readonly::agent::ReadonlyAgentClient;
use golem_rust::agentic::{Config, SnapshotRestoreContext};
use golem_rust::bindings::golem::api::context::allow_forwarding_trace_context_headers;
use golem_rust::retry::{
    NamedRetryPolicy, PolicyNode, PredicateNode, RetryPolicy, RetryPredicate, get_retry_policies,
    set_retry_policy,
};
use golem_rust::{ConfigSchema, agent_definition, agent_implementation, create_promise};
use serde::Serialize;
use std::sync::atomic::{AtomicU32, Ordering};

static CONSTRUCTOR_CALLS: AtomicU32 = AtomicU32::new(0);
static LOAD_CALLS: AtomicU32 = AtomicU32::new(0);

#[derive(ConfigSchema)]
pub struct SnapshotLoadProbeConfig {
    pub marker: String,
}

#[agent_definition(serial = true, snapshotting = "enabled")]
pub trait SnapshotLoadProbe {
    fn new(mode: String, #[agent_config] config: Config<SnapshotLoadProbeConfig>) -> Self;

    fn increment(&mut self) -> u64;

    fn status(&self) -> String;

    /// Sets the retry policy `name` and stops forwarding trace context headers: agent-wide host
    /// state that only these calls set.
    fn set_host_state(&mut self, name: String);

    /// The names of the agent's retry policies, sorted.
    fn retry_policy_names(&self) -> Vec<String>;

    /// Sends a POST request to `url`.
    async fn post(&self, url: String);
}

struct SnapshotLoadProbeImpl {
    value: u64,
    loaded_value: Option<u64>,
    origin: &'static str,
    mode: String,
    agent_type: String,
    agent_id: Option<String>,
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
    agent_type: &'a str,
    agent_id: &'a Option<String>,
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
            agent_type: "SnapshotLoadProbe".to_string(),
            agent_id: None,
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
            agent_type: &self.agent_type,
            agent_id: &self.agent_id,
            config_marker: &self.config_marker,
            read_bytes: self.read_bytes,
            constructor_calls_at_restore: self.constructor_calls_at_restore,
            constructor_calls_now: CONSTRUCTOR_CALLS.load(Ordering::SeqCst),
            load_calls_now: LOAD_CALLS.load(Ordering::SeqCst),
        })
        .expect("snapshot load probe status should serialize")
    }

    fn set_host_state(&mut self, name: String) {
        set_retry_policy(&NamedRetryPolicy {
            name,
            priority: 1,
            predicate: RetryPredicate {
                nodes: vec![PredicateNode::PredTrue],
            },
            policy: RetryPolicy {
                nodes: vec![PolicyNode::Periodic(1_000_000_000u64)],
            },
        });
        allow_forwarding_trace_context_headers(false);
    }

    fn retry_policy_names(&self) -> Vec<String> {
        let mut names: Vec<String> = get_retry_policies()
            .into_iter()
            .map(|policy| policy.name)
            .collect();
        names.sort();
        names
    }

    async fn post(&self, url: String) {
        let request = golem_rust::http::Request::post(url)
            .body(Vec::new())
            .expect("the request is valid");
        let response = golem_rust::http::send(request)
            .await
            .expect("the request succeeds");
        golem_rust::http::response_bytes(response)
            .await
            .expect("the response body is read");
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
                    let _ = create_promise().await;
                }
                "http" => {
                    let _ = wasi_fetch::Client::new()
                        .get("http://127.0.0.1:1/")
                        .send()
                        .await;
                }
                "rpc" => {
                    let client =
                        ReadonlyAgentClient::upsert("snapshot-load-probe-rpc-target".to_string())
                            .await;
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
            agent_type: context.agent_type,
            agent_id: Some(context.agent_id.uuid.to_string()),
            config_marker,
            read_bytes,
            constructor_calls_at_restore,
        })
    }
}
