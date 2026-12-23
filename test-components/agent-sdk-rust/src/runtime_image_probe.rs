use golem_rust::agentic::SnapshotRestoreContext;
use golem_rust::bindings::golem::api::context::allow_forwarding_trace_context_headers;
use golem_rust::retry::{
    NamedRetryPolicy, PolicyNode, PredicateNode, RetryPolicy, RetryPredicate, get_retry_policies,
    set_retry_policy,
};
use golem_rust::{agent_definition, agent_implementation};
use serde::Serialize;
use std::sync::atomic::{AtomicU32, Ordering};

static CONSTRUCTOR_CALLS: AtomicU32 = AtomicU32::new(0);
static LOAD_CALLS: AtomicU32 = AtomicU32::new(0);

/// Declares runtime image snapshots and also has snapshot hooks, so a restore from an image
/// shows that the load hook did not run.
#[agent_definition(serial = true, snapshotting = "enabled", snapshot_kind = "runtime-image")]
pub trait RuntimeImageProbe {
    fn new(mode: String) -> Self;

    fn increment(&mut self) -> u64;

    fn status(&self) -> String;

    /// Sets the retry policy `name` and stops forwarding trace context headers: agent-wide host
    /// state that an image must keep.
    fn set_host_state(&mut self, name: String);

    /// The names of the agent's retry policies, sorted.
    fn retry_policy_names(&self) -> Vec<String>;

    /// Sends a POST request to `url`.
    async fn post(&self, url: String);
}

struct RuntimeImageProbeImpl {
    value: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeImageProbeStatus {
    value: u64,
    constructor_calls_now: u32,
    load_calls_now: u32,
}

#[agent_implementation]
impl RuntimeImageProbe for RuntimeImageProbeImpl {
    fn new(_mode: String) -> Self {
        CONSTRUCTOR_CALLS.fetch_add(1, Ordering::SeqCst);
        Self { value: 0 }
    }

    fn increment(&mut self) -> u64 {
        self.value += 1;
        self.value
    }

    fn status(&self) -> String {
        serde_json::to_string(&RuntimeImageProbeStatus {
            value: self.value,
            constructor_calls_now: CONSTRUCTOR_CALLS.load(Ordering::SeqCst),
            load_calls_now: LOAD_CALLS.load(Ordering::SeqCst),
        })
        .expect("runtime image probe status should serialize")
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
        _context: SnapshotRestoreContext,
    ) -> Result<Self, String> {
        LOAD_CALLS.fetch_add(1, Ordering::SeqCst);
        let bytes: [u8; 8] = bytes
            .try_into()
            .map_err(|bytes: Vec<u8>| format!("invalid snapshot size: {}", bytes.len()))?;
        Ok(Self {
            value: u64::from_be_bytes(bytes),
        })
    }
}
