use crate::raw_http;
use crate::raw_http::Method;
use futures_concurrency::future::Join;
use golem_rust::agentic::AgentStream;
use golem_rust::bindings::golem::agent::host::{Datetime, WasmRpc};
use golem_rust::bindings::golem::api::oplog::{GetOplog, OplogReadError, SearchOplog};
use golem_rust::golem_agentic::golem::tool::host as tool_host;
use golem_rust::retry::{
    CountBoxConfig, NamedRetryPolicy, PolicyNode, PredicateNode, RetryPolicy, RetryPredicate,
    get_retry_policies, get_retry_policy_by_name, remove_retry_policy, set_retry_policy,
    use_retry_policy,
};
use golem_rust::schema::{IntoTypedSchemaValue, try_into_schema_graph};
use golem_rust::{
    AgentAnyFilter, AgentId, AgentMetadata, ForkResult, FromSchema, GetAgents, IntoSchema,
    PromiseId, SchemaValue, Transaction, UpdateMode, Uuid, agent_definition, agent_implementation,
    encode_schema_value, encode_typed_schema_value, fallible_transaction, fork,
    generate_idempotency_key, get_agent_metadata, get_self_metadata, golem_operation,
    infallible_transaction, oplog_commit, resolve_component_id, update_agent,
};
use serde::{Deserialize, Serialize};

// The module is shared with the tool-streaming Rust caller, which also uses its stdout-drained
// nested calls.
#[path = "../../tool-streaming/rust-caller/src/nested_call.rs"]
#[allow(dead_code)]
mod nested_call;
use nested_call::NestedRpc;

pub(crate) mod gated_host_bindings {
    wit_bindgen::generate!({
        path: "../../sdks/rust/golem-rust/wit",
        world: "golem-rust",
        generate_all,
        generate_unused_types: true,
        with: {
            "golem:core/types@2.0.0": golem_rust::schema::wit::wire,
            "wasi:clocks/system-clock@0.3.0": golem_rust::wasip3::clocks::system_clock,
            "wasi:clocks/types@0.3.0": golem_rust::wasip3::clocks::types,
        }
    });
}

use gated_host_bindings::golem::agent::host as agent_host;
use gated_host_bindings::golem::api::host as host_api;

#[derive(
    Clone,
    IntoSchema,
    FromSchema,
    golem_rust::IntoWire,
    golem_rust::FromWire,
    golem_rust::WireSchema,
    Serialize,
    Deserialize,
)]
pub struct ResolveComponentResult {
    pub component_found: bool,
    pub worker_found: bool,
    pub strict_worker_found: bool,
}

type ToolSummary = (String, String, String, Vec<String>, u64, u64);

#[derive(IntoSchema)]
struct EmptyToolInput {}

fn encode_parameters(
    values: Vec<SchemaValue>,
) -> Result<golem_rust::schema::wit::wire::SchemaValueTree, String> {
    encode_schema_value(&SchemaValue::Record { fields: values })
        .map_err(|error| format!("{error:?}"))
}

fn wire_agent_id(agent_id: AgentId) -> golem_rust::schema::wit::wire::AgentId {
    (&agent_id).into()
}

/// Gets the ID of the keyed agent of `agent_type` whose single constructor parameter is `name`.
async fn lookup_agent_id(
    agent_type: &str,
    name: &str,
) -> Result<Option<golem_rust::schema::wit::wire::AgentId>, String> {
    agent_host::lookup_agent_id(
        agent_type.to_string(),
        encode_parameters(vec![SchemaValue::String(name.to_string())])?,
    )
    .await
    .map_err(|error| format!("{error:?}"))
}

/// The values of the expected request of a failed update, or `None` for another entry.
fn divergence_request(
    entry: &golem_rust::bindings::golem::api::oplog::PublicOplogEntry,
) -> Option<Option<Vec<u64>>> {
    use golem_rust::bindings::golem::api::oplog::{PublicOplogEntry, ReplayStep};

    let PublicOplogEntry::FailedUpdate(update) = entry else {
        return None;
    };
    Some(
        match update
            .divergence
            .as_ref()
            .map(|divergence| &divergence.expected)
        {
            Some(ReplayStep::HostCall(call)) => call.request.as_ref().map(|request| {
                request
                    .value
                    .value_nodes
                    .iter()
                    .filter_map(|node| match node {
                        golem_rust::schema::wit::wire::SchemaValueNode::U64Value(value) => {
                            Some(*value)
                        }
                        _ => None,
                    })
                    .collect()
            }),
            _ => None,
        },
    )
}

fn encode_tool_input(
    _input: String,
) -> Result<golem_rust::schema::wit::wire::TypedSchemaValue, String> {
    let input = EmptyToolInput {}
        .into_typed_schema_value()
        .map_err(|error| format!("{error:?}"))?;
    encode_typed_schema_value(&input).map_err(|error| format!("{error:?}"))
}

#[agent_definition(serial = true)]
pub trait GolemHostApi {
    fn new(name: String) -> Self;

    async fn resolve_component(&self) -> ResolveComponentResult;

    async fn create_promise(&self) -> PromiseId;
    fn await_promise(&self, promise_id: PromiseId) -> Vec<u8>;
    /// Makes `count` local durable calls, which commit nothing explicitly, then awaits the promise.
    fn local_calls_then_await_promise(&self, count: u64, promise_id: PromiseId) -> Vec<u8>;
    async fn create_and_await_promise(&self) -> Vec<u8>;
    fn fail_with_custom_max_retries(&self, max_retries: u64);
    fn trap_after_recorded_effect(&self, authority: String, via_host: bool) -> String;
    async fn explicit_commit(&self, replicas: u8);
    async fn fallible_transaction_test(&self) -> u64;
    async fn infallible_transaction_test(&self) -> u64;
    async fn fork_test(&self, input: String) -> String;

    async fn get_workers(
        &self,
        agent_type: String,
        filter: Option<AgentAnyFilter>,
        precise: bool,
    ) -> Vec<AgentMetadata>;
    async fn get_agents_next_result(&self, agent_type: String) -> Result<u64, String>;
    async fn get_agents_across_promise(
        &self,
        agent_type: String,
        promise_id: PromiseId,
    ) -> Result<Vec<Vec<String>>, String>;
    async fn get_self_metadata_result(&self) -> Result<String, String>;
    async fn lookup_agent_id_result(
        &self,
        agent_type: String,
        name: String,
    ) -> Result<bool, String>;
    async fn self_fork_result(&self) -> Result<String, String>;
    async fn get_self_uri(&self) -> AgentMetadata;
    async fn get_worker_metadata(&self, agent_id: AgentId) -> Option<AgentMetadata>;
    async fn update_worker(
        &self,
        agent_id: AgentId,
        component_revision: u64,
        update_mode: UpdateMode,
    );
    fn generate_idempotency_keys(&self) -> (Uuid, Uuid);
    fn list_retry_policy_names(&self) -> Vec<String>;
    fn get_retry_policy_count(&self) -> u64;
    fn set_simple_count_retry_policy(&self, name: String, priority: u32, max_retries: u32);
    fn remove_named_retry_policy(&self, name: String);
    fn has_retry_policy(&self, name: String) -> bool;
    async fn retry_resolved_policy(&self, status: Option<u16>) -> Result<u64, String>;

    async fn get_all_tools(&self) -> Vec<ToolSummary>;
    async fn get_tool(&self, name: String) -> Option<ToolSummary>;
    async fn record_all_tools(&mut self) -> Vec<ToolSummary>;
    fn get_recorded_tools(&self) -> Vec<ToolSummary>;
    async fn outbound_agent_rpc_trigger_result(
        &self,
        agent_type: String,
        constructor: String,
        method: String,
    ) -> Result<(), String>;
    async fn outbound_agent_rpc_invoke_and_await_result(
        &self,
        agent_type: String,
        constructor: String,
        method: String,
    ) -> Result<(), String>;
    async fn lend_rpc_scope_for_upsert(
        &self,
        target: String,
        witness: String,
        begin: PromiseId,
        discard: PromiseId,
        agent_owner: String,
    ) -> Option<Result<(), String>>;
    async fn outbound_agent_rpc_create_unkeyed_result(
        &self,
        agent_type: String,
        constructor: String,
    ) -> Result<String, String>;

    /// Calls `method` on the existing agent with the ID `agent_id`.
    async fn outbound_agent_rpc_invoke_by_id_and_await_result(
        &self,
        agent_type: String,
        agent_id: Uuid,
        method: String,
    ) -> Result<(), String>;
    /// Schedules `method` on the agent and gives the ID of the invocation in its text form.
    async fn outbound_agent_rpc_schedule_result(
        &self,
        agent_type: String,
        constructor: String,
        method: String,
    ) -> Result<String, String>;
    /// Creates an RPC handle to the agent, calls `method` through it, and keeps the handle for
    /// the `kept_agent_rpc_*` methods of later invocations.
    async fn keep_agent_rpc(
        &mut self,
        agent_type: String,
        constructor: String,
        method: String,
    ) -> Result<(), String>;
    async fn kept_agent_rpc_invoke_and_await_result(&self, method: String) -> Result<(), String>;
    async fn kept_agent_rpc_trigger_result(&self, method: String) -> Result<(), String>;
    /// Schedules `method` through the kept handle for a time that never comes due in a test.
    async fn kept_agent_rpc_schedule_result(&self, method: String) -> Result<(), String>;
    /// Calls a method returning `AgentStream<u64>` through the kept handle and drains the stream.
    async fn kept_agent_rpc_invoke_and_await_u64_stream_result(
        &self,
        method: String,
    ) -> Result<Vec<u64>, String>;
    async fn read_own_oplog_result(&self) -> Result<(), String>;
    async fn search_own_oplog_result(&self, query: String) -> Result<(), String>;
    /// Reads a search of the agent's own oplog until it ends, and gives the number of batches.
    /// Fails when the search has not ended after `max_batches` batches.
    async fn search_own_oplog_to_end(&self, query: String, max_batches: u64)
    -> Result<u64, String>;
    /// Opens a search of the agent's own oplog, reads its first batch, and keeps the search for
    /// `continue_kept_oplog_search`.
    async fn open_kept_oplog_search(&mut self, query: String) -> Result<(), String>;
    /// Reads the kept search until it ends, and gives the indexes of the entries that it found.
    /// Fails when the search has not ended after `max_batches` batches.
    async fn continue_kept_oplog_search(&self, max_batches: u64) -> Result<Vec<u64>, String>;
    /// Opens a search of the oplog of `agent_id` for `query`, reads its first batch, and keeps the
    /// search for `continue_kept_oplog_search`.
    async fn open_kept_oplog_search_of(
        &mut self,
        agent_id: AgentId,
        query: String,
    ) -> Result<(), String>;
    /// Opens a read of the oplog of `agent_id` from `start`, reads its first batch, and keeps the
    /// read for `continue_kept_oplog_read`.
    async fn open_kept_oplog_read(&mut self, agent_id: AgentId, start: u64) -> Result<(), String>;
    /// Reads the kept read until it ends, and gives the number of entries that it read. Fails
    /// when the read has not ended after `max_batches` batches.
    async fn continue_kept_oplog_read(&self, max_batches: u64) -> Result<u64, String>;
    async fn read_oplog_result(&self, agent_id: AgentId) -> Result<(), String>;
    /// Reads the first batch of the agent's oplog from `start`, and gives the number of its
    /// entries.
    async fn read_oplog_batch_size(
        &self,
        agent_id: AgentId,
        start: u64,
    ) -> Result<Option<u64>, String>;
    /// Reads the first batch of the agent's oplog from `start`, and gives the name of each agent
    /// method invocation in it with the `u64` values of its decoded input.
    async fn read_oplog_method_inputs(
        &self,
        agent_id: AgentId,
        start: u64,
    ) -> Result<Vec<(String, Vec<u64>)>, String>;
    /// Reads the first batch of the agent's oplog from `start`, and gives the method name of each
    /// finished agent method invocation in it with the `u64` values of its decoded output.
    async fn read_oplog_method_outputs(
        &self,
        agent_id: AgentId,
        start: u64,
    ) -> Result<Vec<(String, Vec<u64>)>, String>;
    /// The number of entries in the first batch from `start`, and the values of the expected
    /// request of each failed update in it.
    async fn read_oplog_divergence_requests(
        &self,
        agent_id: AgentId,
        start: u64,
    ) -> Result<Option<(u64, Vec<Option<Vec<u64>>>)>, String>;
    /// The index of each failed update in the first batch of a search, with the values of its
    /// expected request.
    async fn search_oplog_divergence_requests(
        &self,
        agent_id: AgentId,
        query: String,
    ) -> Result<Option<Vec<(u64, Option<Vec<u64>>)>>, String>;
    async fn search_oplog_result(
        &mut self,
        agent_id: AgentId,
        query: String,
    ) -> Result<Option<Vec<u64>>, String>;
    /// The index of each entry in the first batch of a search, with the start indexes of the
    /// entity invocations that executed it, from the root to the immediate one; none for an entry
    /// that the agent itself executed.
    async fn search_oplog_attributions(
        &self,
        agent_id: AgentId,
        query: String,
    ) -> Result<Option<Vec<(u64, Vec<u64>)>>, String>;
    /// Enriches a forged raw failed update at `entry_index` of the agent's own oplog, whose
    /// divergence names `divergence_index` with an expected host call of unknown request.
    async fn enrich_forged_failed_update_result(
        &self,
        entry_index: u64,
        divergence_index: Option<u64>,
    ) -> Result<(), String>;
    /// Enriches a forged raw failed update at `entry_index` of the oplog of `agent_id`, whose
    /// divergence names `divergence_index` with an expected host call of unknown request.
    async fn enrich_forged_failed_update_of(
        &self,
        agent_id: AgentId,
        entry_index: u64,
        divergence_index: u64,
    ) -> Result<(), String>;
    /// Enriches a forged raw `AgentInvocationFinished` at `entry_index` of the oplog of
    /// `agent_id`, whose result refers to the `AgentInvocationReturned` at `returned_index`.
    async fn enrich_forged_finished_result(
        &self,
        agent_id: AgentId,
        entry_index: u64,
        returned_index: u64,
    ) -> Result<(), String>;
    /// Enriches a forged raw `AgentInvocationFinished` at `entry_index` of the oplog of
    /// `agent_id`, which holds the serialized `result` and names the tool result contract at
    /// `contract_index`.
    async fn enrich_forged_finished_contract(
        &self,
        agent_id: AgentId,
        entry_index: u64,
        contract_index: u64,
        result: Vec<u8>,
    ) -> Result<(), String>;
    /// Enriches a forged raw `End` at `entry_index` of the oplog of `agent_id`, whose call starts
    /// at `start_index` and whose inline response holds the serialized `response`.
    async fn enrich_forged_end(
        &self,
        agent_id: AgentId,
        entry_index: u64,
        start_index: u64,
        response: Vec<u8>,
    ) -> Result<(), String>;
    /// Enriches a forged raw `Log` at `entry_index` of the oplog of `agent_id`, whose writer is
    /// the agent invocation that starts at `invocation_index`, and gives the invocation ID that
    /// the enriched line names.
    async fn enrich_forged_log(
        &self,
        agent_id: AgentId,
        entry_index: u64,
        invocation_index: u64,
    ) -> Result<Option<String>, String>;
    fn get_config_value_result(&self, key: Vec<String>) -> Result<(), String>;
    async fn create_webhook_result(&self, promise_id: PromiseId) -> Result<(), String>;
    async fn get_agent_metadata_result(&self, agent_id: AgentId) -> Result<bool, String>;
    async fn update_agent_result(&self, agent_id: AgentId, revision: u64) -> Result<(), String>;
    async fn fork_agent_result(
        &self,
        source_agent_id: AgentId,
        oplog_index: u64,
    ) -> Result<(), String>;
    async fn revert_agent_result(&self, agent_id: AgentId, oplog_index: u64) -> Result<(), String>;
    async fn revert_last_invocations_result(
        &self,
        agent_id: AgentId,
        count: u64,
    ) -> Result<(), String>;
    async fn tool_rpc_trigger_result(
        &self,
        tool_name: String,
        command_path: Vec<String>,
        input: String,
    ) -> Result<(), String>;
    async fn tool_rpc_spawned_invoke_and_await_result(
        &self,
        tool_name: String,
        command_path: Vec<String>,
        input: String,
    ) -> Result<(), String>;
    async fn tool_rpc_invoke_and_await_result(
        &self,
        tool_name: String,
        command_path: Vec<String>,
        input: String,
    ) -> Result<(), String>;
    async fn tool_rpc_collect_stdout(
        &self,
        tool_name: String,
        checkpoint: Option<String>,
    ) -> (Result<(), String>, Result<Vec<u8>, String>);
    async fn tool_rpc_cancel_and_collect_stdout(
        &self,
        tool_name: String,
    ) -> (Result<(), String>, Vec<u8>, Option<String>);
}

#[agent_definition(mode = "ephemeral", serial = true)]
pub trait EphemeralPromise {
    fn new(name: String) -> Self;
    async fn create_and_await_promise(&self) -> Vec<u8>;
    /// Awaits its own promise in `turns` turns of `turn_millis` each, then completes it and
    /// awaits it once more. A turn that times out drops its wait, which cancels the host call;
    /// with `keep_waits` it leaves the wait running in a spawned task instead, as a guest
    /// runtime does when it cannot cancel an import.
    async fn await_promise_in_turns(
        &self,
        turns: u32,
        turn_millis: u64,
        keep_waits: bool,
    ) -> Vec<u8>;
}

pub struct EphemeralPromiseImpl;

#[agent_implementation]
impl EphemeralPromise for EphemeralPromiseImpl {
    fn new(_name: String) -> Self {
        Self
    }

    async fn create_and_await_promise(&self) -> Vec<u8> {
        golem_rust::blocking_await_promise(&golem_rust::create_promise().await)
    }

    async fn await_promise_in_turns(
        &self,
        turns: u32,
        turn_millis: u64,
        keep_waits: bool,
    ) -> Vec<u8> {
        use futures_concurrency::future::Race;

        let promise_id = golem_rust::create_promise().await;
        for _ in 0..turns {
            let timer = async {
                golem_rust::wasip3::clocks::monotonic_clock::wait_for(
                    turn_millis.saturating_mul(1_000_000),
                )
                .await;
                None
            };
            if keep_waits {
                let id = promise_id.clone();
                wit_bindgen::spawn_local(async move {
                    golem_rust::await_promise(&id).await;
                });
                timer.await;
            } else if let Some(result) = (
                async { Some(golem_rust::await_promise(&promise_id).await) },
                timer,
            )
                .race()
                .await
            {
                return result;
            }
        }
        golem_rust::complete_promise(&promise_id, &[7, 7]).await;
        golem_rust::await_promise(&promise_id).await
    }
}

pub struct GolemHostApiImpl {
    _name: String,
    recorded_tools: Option<Vec<ToolSummary>>,
    kept_rpc: Option<WasmRpc>,
    kept_search: Option<SearchOplog>,
    kept_read: Option<GetOplog>,
}

impl GolemHostApiImpl {
    fn kept_rpc(&self) -> &WasmRpc {
        self.kept_rpc
            .as_ref()
            .expect("keep_agent_rpc must be called before a kept_agent_rpc method")
    }
}

fn summarize_tool(tool: tool_host::RegisteredTool) -> ToolSummary {
    let (summary, aliases) = tool
        .definition
        .commands
        .nodes
        .first()
        .map(|node| (node.doc.summary.clone(), node.aliases.clone()))
        .unwrap_or_default();
    let uuid = tool.implemented_by.uuid;
    (
        tool.lookup_name,
        tool.definition.version,
        summary,
        aliases,
        uuid.high_bits,
        uuid.low_bits,
    )
}

#[agent_definition(serial = true)]
pub trait ToolDiscoveryOther {
    fn new(name: String) -> Self;

    async fn get_all_tools(&self) -> Vec<ToolSummary>;
}

pub struct ToolDiscoveryOtherImpl {
    _name: String,
}

#[agent_implementation]
impl ToolDiscoveryOther for ToolDiscoveryOtherImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    async fn get_all_tools(&self) -> Vec<ToolSummary> {
        tool_host::get_all_tools()
            .await
            .into_iter()
            .map(summarize_tool)
            .collect()
    }
}

#[agent_implementation]
impl GolemHostApi for GolemHostApiImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            recorded_tools: None,
            kept_rpc: None,
            kept_search: None,
            kept_read: None,
        }
    }

    async fn resolve_component(&self) -> ResolveComponentResult {
        let component_id = resolve_component_id("component-resolve-target").await;
        let worker_id = lookup_agent_id("RpcCounter", "counter-1")
            .await
            .expect("agent lookup failed");
        let strict_worker_id = lookup_agent_id("RpcCounter", "counter-2")
            .await
            .expect("agent lookup failed");
        ResolveComponentResult {
            component_found: component_id.is_some(),
            worker_found: worker_id.is_some(),
            strict_worker_found: strict_worker_id.is_some(),
        }
    }

    async fn create_promise(&self) -> PromiseId {
        golem_rust::create_promise().await
    }

    fn await_promise(&self, promise_id: PromiseId) -> Vec<u8> {
        golem_rust::blocking_await_promise(&promise_id)
    }

    fn local_calls_then_await_promise(&self, count: u64, promise_id: PromiseId) -> Vec<u8> {
        for _ in 0..count {
            let _ = wasi::clocks::wall_clock::now();
        }
        golem_rust::blocking_await_promise(&promise_id)
    }

    async fn create_and_await_promise(&self) -> Vec<u8> {
        golem_rust::blocking_await_promise(&golem_rust::create_promise().await)
    }

    fn fail_with_custom_max_retries(&self, max_retries: u64) {
        let policy = NamedRetryPolicy {
            name: "__fail_with_custom_max_retries".to_string(),
            priority: 0,
            predicate: RetryPredicate {
                nodes: vec![PredicateNode::PredTrue],
            },
            policy: RetryPolicy {
                nodes: vec![
                    PolicyNode::CountBox(CountBoxConfig {
                        max_retries: max_retries as u32,
                        inner: 1,
                    }),
                    PolicyNode::Periodic(1_000_000_000u64), // 1 second
                ],
            },
        };
        let _guard = use_retry_policy(policy);

        panic!("Fail now");
    }

    fn trap_after_recorded_effect(&self, authority: String, via_host: bool) -> String {
        let (status, _) = raw_http::request(Method::Post, &authority, "/effect", None, None);
        assert_eq!(status, 200);
        if via_host {
            host_api::trap("terminal compensation failure");
        } else {
            panic!("terminal compensation failure");
        }
        "trap returned".to_string()
    }

    async fn explicit_commit(&self, replicas: u8) {
        let now = std::time::SystemTime::now();
        println!("Starting commit with {replicas} replicas at {now:?}");
        oplog_commit(replicas).await;
        println!("Finished commit");
    }

    async fn fallible_transaction_test(&self) -> u64 {
        fallible_transaction(|tx| {
            golem_rust::boxed(async move {
                tx.transaction_step(1).await?;
                tx.transaction_step(2).await?;
                if tx.transaction_step(3).await? {
                    tx.fail("fail after 3".to_string()).await?
                }
                tx.transaction_step(4).await?;
                Ok(11)
            })
        })
        .await
        .expect("Transaction failed")
    }

    async fn infallible_transaction_test(&self) -> u64 {
        infallible_transaction(|tx| {
            golem_rust::boxed(async move {
                tx.transaction_step(1).await?;
                tx.transaction_step(2).await?;
                if tx.transaction_step(3).await? {
                    return Err("retry after 3".to_string());
                }
                tx.transaction_step(4).await?;
                Ok(11)
            })
        })
        .await
        .unwrap_or_else(|failure| match failure {
            golem_rust::TransactionFailure::RetryExhausted(_) => 0,
            golem_rust::TransactionFailure::RetryPolicyError { .. } => 1,
            golem_rust::TransactionFailure::FailedAndRolledBackPartially { .. } => 2,
            golem_rust::TransactionFailure::FailedAndRolledBackCompletely(_) => 3,
        })
    }

    async fn fork_test(&self, input: String) -> String {
        let port = std::env::var("PORT").unwrap_or("9999".to_string());
        let authority = format!("localhost:{port}");
        let self_name = get_self_metadata()
            .await
            .expect("self metadata access should be allowed")
            .agent_id
            .uuid
            .to_string();

        let path = format!("/fork-test/step1/{self_name}/{input}");
        println!("Sending GET {path}");

        let (_status, body) = raw_http::request(Method::Get, &authority, &path, None, None);
        let part1_raw = String::from_utf8(body).expect("Invalid response");
        println!("Received {part1_raw}");

        let part1: String = serde_json::from_str(&part1_raw).unwrap();

        let path = match fork().await.expect("self fork should be allowed") {
            ForkResult::Original(details) => {
                let uuid = details.forked_agent_id.uuid;
                format!("/fork-test/step2/{self_name}/original/{uuid}")
            }
            ForkResult::Forked(details) => {
                let self_name = get_self_metadata()
                    .await
                    .expect("self metadata access should be allowed")
                    .agent_id
                    .uuid
                    .to_string();
                let uuid = details.forked_agent_id.uuid;
                format!("/fork-test/step2/{self_name}/forked/{uuid}")
            }
        };

        println!("Trying to call {path}");
        let (_status, body) = raw_http::request(Method::Get, &authority, &path, None, None);
        let part2_raw = String::from_utf8(body).expect("Invalid response");
        println!("Received {part2_raw}");

        let part2: String = serde_json::from_str(&part2_raw).unwrap();

        format!("{part1}::{part2}")
    }

    async fn get_workers(
        &self,
        agent_type: String,
        filter: Option<AgentAnyFilter>,
        precise: bool,
    ) -> Vec<AgentMetadata> {
        let mut workers: Vec<AgentMetadata> = Vec::new();
        let getter = GetAgents::new(&agent_type, filter.as_ref(), precise);
        while let Some(values) = getter
            .get_next()
            .await
            .expect("agent enumeration should be allowed")
        {
            workers.extend(values);
        }
        workers
    }

    async fn get_agents_next_result(&self, agent_type: String) -> Result<u64, String> {
        let getter = host_api::GetAgents::new(&agent_type, None, false);
        getter
            .get_next()
            .await
            .map(|agents| agents.map_or(0, |agents| agents.len() as u64))
            .map_err(|error| format!("{error:?}"))
    }

    async fn get_agents_across_promise(
        &self,
        agent_type: String,
        promise_id: PromiseId,
    ) -> Result<Vec<Vec<String>>, String> {
        let getter = GetAgents::new(&agent_type, None, false);
        let first = getter
            .get_next()
            .await
            .map_err(|error| format!("{error:?}"))?
            .ok_or_else(|| "expected first agent page".to_string())?;

        golem_rust::await_promise(&promise_id).await;

        let second = getter
            .get_next()
            .await
            .map_err(|error| format!("{error:?}"))?
            .ok_or_else(|| "expected second agent page".to_string())?;
        if getter
            .get_next()
            .await
            .map_err(|error| format!("{error:?}"))?
            .is_some()
        {
            return Err("expected agent enumeration to be exhausted".to_string());
        }

        Ok(vec![
            first
                .into_iter()
                .map(|metadata| metadata.agent_id.uuid.to_string())
                .collect(),
            second
                .into_iter()
                .map(|metadata| metadata.agent_id.uuid.to_string())
                .collect(),
        ])
    }

    async fn get_self_metadata_result(&self) -> Result<String, String> {
        host_api::get_self_metadata()
            .await
            .map(|metadata| golem_rust::Uuid::from(metadata.agent_id.uuid).to_string())
            .map_err(|error| format!("{error:?}"))
    }

    async fn lookup_agent_id_result(
        &self,
        agent_type: String,
        name: String,
    ) -> Result<bool, String> {
        lookup_agent_id(&agent_type, &name)
            .await
            .map(|agent_id| agent_id.is_some())
    }

    async fn self_fork_result(&self) -> Result<String, String> {
        println!("fork checkpoint");
        host_api::fork()
            .await
            .map(|result| match result {
                host_api::ForkResult::Original(_) => "original".to_string(),
                host_api::ForkResult::Forked(_) => "forked".to_string(),
            })
            .map_err(|error| format!("{error:?}"))
    }

    async fn get_self_uri(&self) -> AgentMetadata {
        get_self_metadata()
            .await
            .expect("self metadata access should be allowed")
    }

    async fn get_worker_metadata(&self, agent_id: AgentId) -> Option<AgentMetadata> {
        get_agent_metadata(&agent_id).await
    }

    async fn update_worker(
        &self,
        agent_id: AgentId,
        component_revision: u64,
        update_mode: UpdateMode,
    ) {
        update_agent(&agent_id, component_revision, update_mode)
            .await
            .expect("agent update should be allowed");
    }

    fn generate_idempotency_keys(&self) -> (Uuid, Uuid) {
        let key1 = generate_idempotency_key();
        let key2 = generate_idempotency_key();
        (key1, key2)
    }

    fn list_retry_policy_names(&self) -> Vec<String> {
        let mut names: Vec<String> = get_retry_policies().into_iter().map(|p| p.name).collect();
        names.sort();
        names
    }

    fn get_retry_policy_count(&self) -> u64 {
        get_retry_policies().len() as u64
    }

    fn set_simple_count_retry_policy(&self, name: String, priority: u32, max_retries: u32) {
        let policy = NamedRetryPolicy {
            name,
            priority,
            predicate: RetryPredicate {
                nodes: vec![PredicateNode::PredTrue],
            },
            policy: RetryPolicy {
                nodes: vec![
                    PolicyNode::CountBox(CountBoxConfig {
                        max_retries,
                        inner: 1,
                    }),
                    PolicyNode::Periodic(1_000_000_000u64),
                ],
            },
        };
        set_retry_policy(&policy);
    }

    fn remove_named_retry_policy(&self, name: String) {
        remove_retry_policy(&name);
    }

    fn has_retry_policy(&self, name: String) -> bool {
        get_retry_policy_by_name(&name).is_some()
    }

    async fn retry_resolved_policy(&self, status: Option<u16>) -> Result<u64, String> {
        use golem_rust::retry::{NamedPolicy, Policy, Predicate, PredicateValue, RetrySchedule};

        let policy = Policy::immediate()
            .max_retries(2)
            .only_when(Predicate::eq("status-code", 503_u16))
            .union(Policy::immediate().max_retries(1));
        golem_rust::retry::set_named_policy(
            &NamedPolicy::named("local-parity", policy).priority(u32::MAX),
        )
        .map_err(|error| format!("{error:?}"))?;
        let properties: Vec<_> = status
            .map(|value| {
                (
                    "status-code".to_string(),
                    PredicateValue::Integer(value.into()),
                )
            })
            .into_iter()
            .collect();
        let raw = golem_rust::retry::resolve_retry_policy("test", "local-parity", &properties)?
            .ok_or("No retry policy matched")?;
        let schedule = RetrySchedule::try_from(&raw).map_err(|error| format!("{error:?}"))?;
        let mut attempts = 0;
        let _: Result<(), ()> = schedule
            .retry_with_properties(
                async || {
                    attempts += 1;
                    Err(())
                },
                |_| properties.clone(),
            )
            .await;
        Ok(attempts)
    }

    async fn get_all_tools(&self) -> Vec<ToolSummary> {
        tool_host::get_all_tools()
            .await
            .into_iter()
            .map(summarize_tool)
            .collect()
    }

    async fn get_tool(&self, name: String) -> Option<ToolSummary> {
        tool_host::get_tool(name).await.map(summarize_tool)
    }

    async fn record_all_tools(&mut self) -> Vec<ToolSummary> {
        let tools = self.get_all_tools().await;
        self.recorded_tools = Some(tools.clone());
        tools
    }

    fn get_recorded_tools(&self) -> Vec<ToolSummary> {
        self.recorded_tools
            .clone()
            .expect("record_all_tools must be called before get_recorded_tools")
    }

    async fn outbound_agent_rpc_trigger_result(
        &self,
        agent_type: String,
        constructor: String,
        method: String,
    ) -> Result<(), String> {
        let rpc = WasmRpc::upsert(
            agent_type,
            encode_parameters(vec![SchemaValue::String(constructor)])?,
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
        rpc.trigger(method, encode_parameters(Vec::new())?)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn outbound_agent_rpc_invoke_and_await_result(
        &self,
        agent_type: String,
        constructor: String,
        method: String,
    ) -> Result<(), String> {
        let rpc = WasmRpc::upsert(
            agent_type,
            encode_parameters(vec![SchemaValue::String(constructor)])?,
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
        rpc.invoke_and_await(method, encode_parameters(Vec::new())?, None)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn lend_rpc_scope_for_upsert(
        &self,
        target: String,
        witness: String,
        begin: PromiseId,
        discard: PromiseId,
        agent_owner: String,
    ) -> Option<Result<(), String>> {
        use crate::snapshot_card_recovery::ScopeCardAgentClient;
        use golem_rust::permissions::{self, Bounds, PatternGrant, WalletCard};
        let parent = permissions::wallet()
            .await
            .into_iter()
            .find_map(|card| match card {
                WalletCard::Template(card) => Some(card),
                _ => None,
            })
            .expect("scope lender has its initial template");
        let agent_grant = parent
            .inspect()
            .await
            .expect("inspect the scope lender's template")
            .lower_positive
            .into_iter()
            .find(|grant| grant.class == "agent")
            .expect("the scope lender's template grants agent access");
        let scope = permissions::derive_scope(
            &[(&parent).into()],
            &Bounds {
                lower_positive: vec![PatternGrant {
                    owner: agent_owner,
                    ..agent_grant
                }],
                ..Bounds::default()
            },
        )
        .await
        .expect("derive RPC scope");
        ScopeCardAgentClient::upsert(target)
            .await
            .with_scope_card(&scope)
            .upsert_before_return(witness, begin, discard)
            .await
    }

    async fn outbound_agent_rpc_create_unkeyed_result(
        &self,
        agent_type: String,
        constructor: String,
    ) -> Result<String, String> {
        let created = WasmRpc::create(
            agent_type,
            encode_parameters(vec![SchemaValue::String(constructor)])?,
            golem_rust::bindings::golem::agent::host::CreateOptions {
                keyed: false,
                agent_config: Vec::new(),
                env: Vec::new(),
            },
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
        Ok(golem_rust::Uuid::from(created.agent_id.uuid).to_string())
    }

    async fn outbound_agent_rpc_invoke_by_id_and_await_result(
        &self,
        agent_type: String,
        agent_id: Uuid,
        method: String,
    ) -> Result<(), String> {
        let rpc = WasmRpc::get_by_id(agent_type, AgentId { uuid: agent_id }.into())
            .await
            .map_err(|error| format!("{error:?}"))?;
        rpc.invoke_and_await(method, encode_parameters(Vec::new())?, None)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn outbound_agent_rpc_schedule_result(
        &self,
        agent_type: String,
        constructor: String,
        method: String,
    ) -> Result<String, String> {
        let rpc = WasmRpc::upsert(
            agent_type,
            encode_parameters(vec![SchemaValue::String(constructor)])?,
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
        let invocation = rpc
            .schedule(
                Datetime {
                    seconds: 0,
                    nanoseconds: 0,
                },
                method,
                encode_parameters(Vec::new())?,
            )
            .await
            .map_err(|error| format!("{error:?}"))?;
        let id = invocation.id();
        let golem_rust::schema::wit::wire::InvocationOwner::Agent(agent_id) = id.owner else {
            return Err("the scheduled invocation has no agent owner".to_string());
        };
        Ok(format!(
            "{}.{}",
            golem_rust::Uuid::from(agent_id.uuid),
            golem_rust::Uuid::from(id.id)
        ))
    }

    async fn keep_agent_rpc(
        &mut self,
        agent_type: String,
        constructor: String,
        method: String,
    ) -> Result<(), String> {
        let rpc = WasmRpc::upsert(
            agent_type,
            encode_parameters(vec![SchemaValue::String(constructor)])?,
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
        rpc.invoke_and_await(method, encode_parameters(Vec::new())?, None)
            .await
            .map_err(|error| format!("{error:?}"))?;
        self.kept_rpc = Some(rpc);
        Ok(())
    }

    async fn kept_agent_rpc_invoke_and_await_result(&self, method: String) -> Result<(), String> {
        self.kept_rpc()
            .invoke_and_await(method, encode_parameters(Vec::new())?, None)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn kept_agent_rpc_trigger_result(&self, method: String) -> Result<(), String> {
        self.kept_rpc()
            .trigger(method, encode_parameters(Vec::new())?)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn kept_agent_rpc_schedule_result(&self, method: String) -> Result<(), String> {
        self.kept_rpc()
            .schedule(
                // 2100-01-01, so the scheduled call never comes due during a test.
                Datetime {
                    seconds: 4_102_444_800,
                    nanoseconds: 0,
                },
                method,
                encode_parameters(Vec::new())?,
            )
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn kept_agent_rpc_invoke_and_await_u64_stream_result(
        &self,
        method: String,
    ) -> Result<Vec<u64>, String> {
        let result = self
            .kept_rpc()
            .invoke_and_await(method.clone(), encode_parameters(Vec::new())?, None)
            .await
            .map_err(|error| format!("{error:?}"))?
            .result
            .ok_or_else(|| format!("{method} returned no value"))?;
        let value =
            golem_rust::decode_schema_value(result).map_err(|error| format!("{error:?}"))?;
        AgentStream::<u64>::from_value(&value)
            .map_err(|error| format!("{error:?}"))?
            .collect()
            .await
            .map_err(|error| format!("{error:?}"))
    }

    async fn read_own_oplog_result(&self) -> Result<(), String> {
        let metadata = get_self_metadata()
            .await
            .map_err(|error| format!("{error:?}"))?;
        let agent_id = wire_agent_id(metadata.agent_id);
        GetOplog::new(agent_id, 0)
            .get_next()
            .await
            .map(|_| ())
            .map_err(|error| match error {
                OplogReadError::PermissionDenied => "permission denied".to_string(),
                OplogReadError::AgentNotFound => "agent not found".to_string(),
                OplogReadError::InternalError(message) => message,
            })
    }

    async fn search_own_oplog_result(&self, query: String) -> Result<(), String> {
        let agent_id = wire_agent_id(
            get_self_metadata()
                .await
                .map_err(|error| format!("{error:?}"))?
                .agent_id,
        );
        SearchOplog::new(agent_id, &query)
            .get_next()
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn search_own_oplog_to_end(
        &self,
        query: String,
        max_batches: u64,
    ) -> Result<u64, String> {
        let agent_id = wire_agent_id(
            get_self_metadata()
                .await
                .map_err(|error| format!("{error:?}"))?
                .agent_id,
        );
        let search = SearchOplog::new(agent_id, &query);
        for batch in 0..max_batches {
            if search
                .get_next()
                .await
                .map_err(|error| format!("{error:?}"))?
                .is_none()
            {
                return Ok(batch);
            }
        }
        Err(format!(
            "the search did not end after {max_batches} batches"
        ))
    }

    async fn open_kept_oplog_search(&mut self, query: String) -> Result<(), String> {
        let agent_id = wire_agent_id(
            get_self_metadata()
                .await
                .map_err(|error| format!("{error:?}"))?
                .agent_id,
        );
        let search = SearchOplog::new(agent_id, &query);
        search
            .get_next()
            .await
            .map_err(|error| format!("{error:?}"))?;
        self.kept_search = Some(search);
        Ok(())
    }

    async fn continue_kept_oplog_search(&self, max_batches: u64) -> Result<Vec<u64>, String> {
        let search = self
            .kept_search
            .as_ref()
            .ok_or("open_kept_oplog_search must be called first")?;
        let mut found = Vec::new();
        for _ in 0..max_batches {
            match search
                .get_next()
                .await
                .map_err(|error| format!("{error:?}"))?
            {
                Some(batch) => found.extend(batch.into_iter().map(|(index, _)| index)),
                None => return Ok(found),
            }
        }
        Err(format!(
            "the search did not end after {max_batches} batches"
        ))
    }

    async fn open_kept_oplog_search_of(
        &mut self,
        agent_id: AgentId,
        query: String,
    ) -> Result<(), String> {
        let search = SearchOplog::new(wire_agent_id(agent_id), &query);
        search
            .get_next()
            .await
            .map_err(|error| format!("{error:?}"))?;
        self.kept_search = Some(search);
        Ok(())
    }

    async fn open_kept_oplog_read(&mut self, agent_id: AgentId, start: u64) -> Result<(), String> {
        let read = GetOplog::new(wire_agent_id(agent_id), start);
        read.get_next()
            .await
            .map_err(|error| format!("{error:?}"))?;
        self.kept_read = Some(read);
        Ok(())
    }

    async fn continue_kept_oplog_read(&self, max_batches: u64) -> Result<u64, String> {
        let read = self
            .kept_read
            .as_ref()
            .ok_or("open_kept_oplog_read must be called first")?;
        let mut entries = 0;
        for _ in 0..max_batches {
            match read
                .get_next()
                .await
                .map_err(|error| format!("{error:?}"))?
            {
                Some(batch) => entries += batch.len() as u64,
                None => return Ok(entries),
            }
        }
        Err(format!("the read did not end after {max_batches} batches"))
    }

    async fn read_oplog_result(&self, agent_id: AgentId) -> Result<(), String> {
        GetOplog::new(wire_agent_id(agent_id), 0)
            .get_next()
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn read_oplog_batch_size(
        &self,
        agent_id: AgentId,
        start: u64,
    ) -> Result<Option<u64>, String> {
        GetOplog::new(wire_agent_id(agent_id), start)
            .get_next()
            .await
            .map(|batch| batch.map(|entries| entries.len() as u64))
            .map_err(|error| format!("{error:?}"))
    }

    async fn read_oplog_method_inputs(
        &self,
        agent_id: AgentId,
        start: u64,
    ) -> Result<Vec<(String, Vec<u64>)>, String> {
        use golem_rust::bindings::golem::api::oplog::{AgentInvocation, PublicOplogEntry};

        let entries = GetOplog::new(wire_agent_id(agent_id), start)
            .get_next()
            .await
            .map_err(|error| format!("{error:?}"))?
            .unwrap_or_default();
        Ok(entries
            .into_iter()
            .filter_map(|entry| match entry.entry {
                PublicOplogEntry::AgentInvocationStarted(started) => match started.invocation {
                    AgentInvocation::AgentMethodInvocation(method) => Some(method),
                    _ => None,
                },
                _ => None,
            })
            .map(|method| {
                let values = method
                    .function_input
                    .value
                    .value_nodes
                    .iter()
                    .filter_map(|node| match node {
                        golem_rust::schema::wit::wire::SchemaValueNode::U64Value(value) => {
                            Some(*value)
                        }
                        _ => None,
                    })
                    .collect();
                (method.method_name, values)
            })
            .collect())
    }

    async fn read_oplog_method_outputs(
        &self,
        agent_id: AgentId,
        start: u64,
    ) -> Result<Vec<(String, Vec<u64>)>, String> {
        use golem_rust::bindings::golem::api::oplog::{AgentInvocationResult, PublicOplogEntry};

        let entries = GetOplog::new(wire_agent_id(agent_id), start)
            .get_next()
            .await
            .map_err(|error| format!("{error:?}"))?
            .unwrap_or_default();
        Ok(entries
            .into_iter()
            .filter_map(|entry| match entry.entry {
                PublicOplogEntry::AgentInvocationFinished(finished) => {
                    match (finished.method_name, finished.result) {
                        (Some(method_name), AgentInvocationResult::AgentMethod(output)) => {
                            Some((method_name, output.output))
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
            .map(|(method_name, output)| {
                let values = output
                    .value
                    .value_nodes
                    .iter()
                    .filter_map(|node| match node {
                        golem_rust::schema::wit::wire::SchemaValueNode::U64Value(value) => {
                            Some(*value)
                        }
                        _ => None,
                    })
                    .collect();
                (method_name, values)
            })
            .collect())
    }

    async fn read_oplog_divergence_requests(
        &self,
        agent_id: AgentId,
        start: u64,
    ) -> Result<Option<(u64, Vec<Option<Vec<u64>>>)>, String> {
        let batch = GetOplog::new(wire_agent_id(agent_id), start)
            .get_next()
            .await
            .map_err(|error| format!("{error:?}"))?;
        Ok(batch.map(|entries| {
            (
                entries.len() as u64,
                entries
                    .iter()
                    .filter_map(|entry| divergence_request(&entry.entry))
                    .collect(),
            )
        }))
    }

    async fn search_oplog_divergence_requests(
        &self,
        agent_id: AgentId,
        query: String,
    ) -> Result<Option<Vec<(u64, Option<Vec<u64>>)>>, String> {
        let batch = SearchOplog::new(wire_agent_id(agent_id), &query)
            .get_next()
            .await
            .map_err(|error| format!("{error:?}"))?;
        Ok(batch.map(|entries| {
            entries
                .iter()
                .filter_map(|(index, entry)| {
                    divergence_request(&entry.entry).map(|request| (*index, request))
                })
                .collect()
        }))
    }

    async fn search_oplog_result(
        &mut self,
        agent_id: AgentId,
        query: String,
    ) -> Result<Option<Vec<u64>>, String> {
        let search = SearchOplog::new(wire_agent_id(agent_id), &query);
        let batch = search
            .get_next()
            .await
            .map_err(|error| format!("{error:?}"))?;
        self.kept_search = Some(search);
        Ok(batch.map(|entries| entries.into_iter().map(|(index, _)| index).collect()))
    }

    async fn search_oplog_attributions(
        &self,
        agent_id: AgentId,
        query: String,
    ) -> Result<Option<Vec<(u64, Vec<u64>)>>, String> {
        use golem_rust::bindings::golem::api::oplog::PublicOplogEntryAttribution;

        let batch = SearchOplog::new(wire_agent_id(agent_id), &query)
            .get_next()
            .await
            .map_err(|error| format!("{error:?}"))?;
        Ok(batch.map(|entries| {
            entries
                .into_iter()
                .map(|(index, entry)| {
                    let starts = match entry.attribution {
                        PublicOplogEntryAttribution::Agent => Vec::new(),
                        PublicOplogEntryAttribution::Entity(context) => context
                            .ancestors
                            .iter()
                            .chain([&context.invocation])
                            .map(|invocation| invocation.start_index)
                            .collect(),
                    };
                    (index, starts)
                })
                .collect()
        }))
    }

    async fn enrich_forged_failed_update_result(
        &self,
        entry_index: u64,
        divergence_index: Option<u64>,
    ) -> Result<(), String> {
        use gated_host_bindings::golem::api::oplog;

        let metadata = host_api::get_self_metadata()
            .await
            .map_err(|error| format!("{error:?}"))?;
        let divergence = divergence_index.map(|oplog_index| oplog::ReplayDivergence {
            oplog_index,
            expected: oplog::ReplayStep::HostCall(oplog::ReplayHostCall {
                function_name: "golem::api::get_self_metadata".to_string(),
                durable_function_type: oplog::WrappedFunctionType::ReadLocal,
                parent_start_index: None,
                invocation_id: None,
                observational_owner: None,
                carries_request: true,
                request: None,
            }),
            actual: oplog::ReplayStep::EndOfHistory,
            mismatched: vec![],
            replay_start: None,
        });
        let entry = oplog::OplogEntry::FailedUpdate(oplog::FailedUpdateParameters {
            timestamp: golem_rust::wasip3::clocks::system_clock::now(),
            target_revision: metadata.component_revision,
            details: None,
            snapshot_assisted_details: None,
            update_attempt_index: None,
            failure_class: oplog::UpdateFailureClass::Divergence,
            divergence,
        });
        oplog::enrich_oplog_entries(
            metadata.environment_id,
            metadata.agent_id,
            vec![(entry_index, entry)],
            metadata.component_revision,
        )
        .await
        .map(|_| ())
    }

    async fn enrich_forged_failed_update_of(
        &self,
        agent_id: AgentId,
        entry_index: u64,
        divergence_index: u64,
    ) -> Result<(), String> {
        use gated_host_bindings::golem::api::oplog;

        let metadata = host_api::get_self_metadata()
            .await
            .map_err(|error| format!("{error:?}"))?;
        let entry = oplog::OplogEntry::FailedUpdate(oplog::FailedUpdateParameters {
            timestamp: golem_rust::wasip3::clocks::system_clock::now(),
            target_revision: metadata.component_revision,
            details: None,
            snapshot_assisted_details: None,
            update_attempt_index: None,
            failure_class: oplog::UpdateFailureClass::Divergence,
            divergence: Some(oplog::ReplayDivergence {
                oplog_index: divergence_index,
                expected: oplog::ReplayStep::HostCall(oplog::ReplayHostCall {
                    function_name: "golem::api::get_self_metadata".to_string(),
                    durable_function_type: oplog::WrappedFunctionType::ReadLocal,
                    parent_start_index: None,
                    invocation_id: None,
                    observational_owner: None,
                    carries_request: true,
                    request: None,
                }),
                actual: oplog::ReplayStep::EndOfHistory,
                mismatched: vec![],
                replay_start: None,
            }),
        });
        oplog::enrich_oplog_entries(
            metadata.environment_id,
            wire_agent_id(agent_id),
            vec![(entry_index, entry)],
            metadata.component_revision,
        )
        .await
        .map(|_| ())
    }

    async fn enrich_forged_finished_result(
        &self,
        agent_id: AgentId,
        entry_index: u64,
        returned_index: u64,
    ) -> Result<(), String> {
        use gated_host_bindings::golem::api::oplog;

        let metadata = host_api::get_self_metadata()
            .await
            .map_err(|error| format!("{error:?}"))?;
        let entry = oplog::OplogEntry::AgentInvocationFinished(
            oplog::RawAgentInvocationFinishedParameters {
                timestamp: golem_rust::wasip3::clocks::system_clock::now(),
                invocation_id: oplog::Uuid {
                    high_bits: 0x2244,
                    low_bits: 0x2244,
                },
                result: oplog::FinishedResult::Returned(returned_index),
                method_name: None,
                consumed_fuel: 0,
                component_revision: metadata.component_revision,
                awaits_settlement: false,
                tool_contract: None,
            },
        );
        oplog::enrich_oplog_entries(
            metadata.environment_id,
            wire_agent_id(agent_id),
            vec![(entry_index, entry)],
            metadata.component_revision,
        )
        .await
        .map(|_| ())
    }

    async fn enrich_forged_finished_contract(
        &self,
        agent_id: AgentId,
        entry_index: u64,
        contract_index: u64,
        result: Vec<u8>,
    ) -> Result<(), String> {
        use gated_host_bindings::golem::api::oplog;

        let metadata = host_api::get_self_metadata()
            .await
            .map_err(|error| format!("{error:?}"))?;
        let entry = oplog::OplogEntry::AgentInvocationFinished(
            oplog::RawAgentInvocationFinishedParameters {
                timestamp: golem_rust::wasip3::clocks::system_clock::now(),
                invocation_id: oplog::Uuid {
                    high_bits: 0x2244,
                    low_bits: 0x2244,
                },
                result: oplog::FinishedResult::Payload(oplog::OplogPayload::Inline(result)),
                method_name: None,
                consumed_fuel: 0,
                component_revision: metadata.component_revision,
                awaits_settlement: false,
                tool_contract: Some(contract_index),
            },
        );
        oplog::enrich_oplog_entries(
            metadata.environment_id,
            wire_agent_id(agent_id),
            vec![(entry_index, entry)],
            metadata.component_revision,
        )
        .await
        .map(|_| ())
    }

    async fn enrich_forged_end(
        &self,
        agent_id: AgentId,
        entry_index: u64,
        start_index: u64,
        response: Vec<u8>,
    ) -> Result<(), String> {
        use gated_host_bindings::golem::api::oplog;

        let metadata = host_api::get_self_metadata()
            .await
            .map_err(|error| format!("{error:?}"))?;
        let entry = oplog::OplogEntry::End(oplog::RawEndParameters {
            timestamp: golem_rust::wasip3::clocks::system_clock::now(),
            start_index,
            response: Some(oplog::OplogPayload::Inline(response)),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: None,
        });
        oplog::enrich_oplog_entries(
            metadata.environment_id,
            wire_agent_id(agent_id),
            vec![(entry_index, entry)],
            metadata.component_revision,
        )
        .await
        .map(|_| ())
    }

    async fn enrich_forged_log(
        &self,
        agent_id: AgentId,
        entry_index: u64,
        invocation_index: u64,
    ) -> Result<Option<String>, String> {
        use gated_host_bindings::golem::api::oplog;

        let metadata = host_api::get_self_metadata()
            .await
            .map_err(|error| format!("{error:?}"))?;
        let entry = oplog::OplogEntry::Log(oplog::RawLogParameters {
            timestamp: golem_rust::wasip3::clocks::system_clock::now(),
            parent_start_index: None,
            invocation: Some(invocation_index),
            level: oplog::LogLevel::Info,
            context: String::new(),
            message: "forged line".to_string(),
            trace_context: None,
        });
        let enriched = oplog::enrich_oplog_entries(
            metadata.environment_id,
            wire_agent_id(agent_id),
            vec![(entry_index, entry)],
            metadata.component_revision,
        )
        .await?;
        match enriched.into_iter().next().map(|enriched| enriched.entry) {
            Some(oplog::PublicOplogEntry::Log(log)) => Ok(log.invocation_id.map(|id| {
                let hex = format!(
                    "{:032x}",
                    (u128::from(id.high_bits) << 64) | u128::from(id.low_bits)
                );
                format!(
                    "{}-{}-{}-{}-{}",
                    &hex[0..8],
                    &hex[8..12],
                    &hex[12..16],
                    &hex[16..20],
                    &hex[20..32]
                )
            })),
            other => Err(format!("the enrichment gave {other:?}, not a log line")),
        }
    }

    fn get_config_value_result(&self, key: Vec<String>) -> Result<(), String> {
        let expected =
            try_into_schema_graph::<Option<String>>().map_err(|error| format!("{error:?}"))?;
        let expected =
            golem_rust::encode_schema_graph(&expected).map_err(|error| format!("{error:?}"))?;
        agent_host::get_config_value(&key, &expected)
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn create_webhook_result(&self, promise_id: PromiseId) -> Result<(), String> {
        agent_host::create_webhook((&promise_id).into())
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn get_agent_metadata_result(&self, agent_id: AgentId) -> Result<bool, String> {
        Ok(host_api::get_agent_metadata(wire_agent_id(agent_id))
            .await
            .is_some())
    }

    async fn update_agent_result(&self, agent_id: AgentId, revision: u64) -> Result<(), String> {
        host_api::update_agent(
            wire_agent_id(agent_id),
            revision,
            host_api::UpdateMode::Automatic,
        )
        .await
        .map_err(|error| format!("{error:?}"))
    }

    async fn fork_agent_result(
        &self,
        source_agent_id: AgentId,
        oplog_index: u64,
    ) -> Result<(), String> {
        host_api::fork_agent(wire_agent_id(source_agent_id), oplog_index)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn revert_agent_result(&self, agent_id: AgentId, oplog_index: u64) -> Result<(), String> {
        host_api::revert_agent(
            wire_agent_id(agent_id),
            host_api::RevertAgentTarget::RevertToOplogIndex(oplog_index),
        )
        .await
        .map_err(|error| format!("{error:?}"))
    }

    async fn revert_last_invocations_result(
        &self,
        agent_id: AgentId,
        count: u64,
    ) -> Result<(), String> {
        host_api::revert_agent(
            wire_agent_id(agent_id),
            host_api::RevertAgentTarget::RevertLastInvocations(count),
        )
        .await
        .map_err(|error| format!("{error:?}"))
    }

    async fn tool_rpc_trigger_result(
        &self,
        tool_name: String,
        command_path: Vec<String>,
        input: String,
    ) -> Result<(), String> {
        tool_host::ToolRpc::create(&tool_name)
            .map_err(|error| format!("{error:?}"))?
            .trigger(command_path, encode_tool_input(input)?, None)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn tool_rpc_spawned_invoke_and_await_result(
        &self,
        tool_name: String,
        command_path: Vec<String>,
        input: String,
    ) -> Result<(), String> {
        nested_call::Rpc::create(&tool_name)
            .map_err(|error| format!("{error:?}"))?
            .start_nested(&command_path, encode_tool_input(input)?, None, None, None)
            .observe()
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn tool_rpc_invoke_and_await_result(
        &self,
        tool_name: String,
        command_path: Vec<String>,
        input: String,
    ) -> Result<(), String> {
        tool_host::ToolRpc::create(&tool_name)
            .map_err(|error| format!("{error:?}"))?
            .invoke_and_await(command_path, encode_tool_input(input)?, None, None, None)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:?}"))
    }

    async fn tool_rpc_collect_stdout(
        &self,
        tool_name: String,
        checkpoint: Option<String>,
    ) -> (Result<(), String>, Result<Vec<u8>, String>) {
        let (stdout_target, mut stdout) = tool_host::create_output().await;
        let result = nested_call::Rpc::create(&tool_name)
            .expect("tool RPC creation failed")
            .start_nested(
                &[],
                encode_tool_input(String::new()).expect("encode empty tool input"),
                None,
                Some(stdout_target),
                None,
            );
        if let Some(checkpoint) = checkpoint {
            let port = std::env::var("MCP_STDOUT_CHECKPOINT_PORT")
                .expect("MCP_STDOUT_CHECKPOINT_PORT is configured");
            raw_http::request_async(
                Method::Get,
                &format!("localhost:{port}"),
                &format!("/checkpoint/{checkpoint}"),
                None,
                None,
            )
            .await;
        }
        let read = async move {
            let mut bytes = Vec::new();
            while let Some(item) = stdout.next().await {
                match item {
                    Ok(chunk) => bytes.extend(chunk),
                    Err(error) => return Err(format!("{error:?}")),
                }
            }
            Ok(bytes)
        };
        let (result, stdout) = (result.observe(), read).join().await;
        (
            result.map(|_| ()).map_err(|error| format!("{error:?}")),
            stdout,
        )
    }

    async fn tool_rpc_cancel_and_collect_stdout(
        &self,
        tool_name: String,
    ) -> (Result<(), String>, Vec<u8>, Option<String>) {
        let (stdout_target, mut stdout) = tool_host::create_output().await;
        let result = nested_call::Rpc::create(&tool_name)
            .expect("tool RPC creation failed")
            .start_nested(
                &[],
                encode_tool_input(String::new()).expect("encode empty tool input"),
                None,
                Some(stdout_target),
                None,
            );
        let port = std::env::var("MCP_STDOUT_CHECKPOINT_PORT")
            .expect("MCP_STDOUT_CHECKPOINT_PORT is configured");
        let checkpoint = async || {
            let response = wasi_fetch::Client::new()
                .get(&format!("http://localhost:{port}/checkpoint/{tool_name}"))
                .send()
                .await
                .expect("MCP cancellation checkpoint request failed");
            assert_eq!(response.status().as_u16(), 200);
            let _ = response.into_body().bytes().await;
        };
        checkpoint().await;
        result.cancel();
        let result = result.observe().await;
        // The cancelled call resolves before its body ends. A reader that starts now frees
        // buffer space, and the body could write more output before it observes the request.
        checkpoint().await;
        let read = async move {
            let mut bytes = Vec::new();
            while let Some(item) = stdout.next().await {
                match item {
                    Ok(chunk) => bytes.extend(chunk),
                    Err(error) => return (bytes, Some(format!("{error:?}"))),
                }
            }
            (bytes, None)
        };
        let stdout = read.await;
        // Make the observed stream terminal part of a subsequent durable claim.
        // Returning it alone does not validate what reconstruction recomputes.
        let _ = tool_host::ToolRpc::create(&tool_name)
            .expect("tool RPC creation failed")
            .invoke_and_await(
                vec![format!("observed-{stdout:?}")],
                encode_tool_input(String::new()).expect("encode empty tool input"),
                None,
                None,
                None,
            )
            .await;
        (
            result.map(|_| ()).map_err(|error| format!("{error:?}")),
            stdout.0,
            stdout.1,
        )
    }
}

#[golem_operation(compensation = compensation_step)]
fn transaction_step(step: u64) -> Result<bool, String> {
    println!("Step {step}");
    Ok(remote_call(step))
}

fn compensation_step(_: bool, step: u64) -> Result<(), String> {
    println!("Compensating step {step}");
    remote_call_undo(step);
    Ok(())
}

fn remote_call(param: u64) -> bool {
    wit_bindgen::block_on(remote_call_async(param))
}

async fn remote_call_async(param: u64) -> bool {
    let port = std::env::var("PORT").unwrap_or("9999".to_string());
    let path = format!("/step/{param}");
    println!("Sending GET {path}");
    let (status, body) =
        raw_http::request_async(Method::Get, &format!("localhost:{port}"), &path, None, None).await;
    let body: bool = serde_json::from_slice(&body).expect("Invalid response");
    println!("Received {status} {body}");
    body
}

fn remote_call_undo(param: u64) -> bool {
    let port = std::env::var("PORT").unwrap_or("9999".to_string());
    let path = format!("/step/{param}");
    println!("Sending DEL {path}");
    let (status, body) = raw_http::request(
        Method::Delete,
        &format!("localhost:{port}"),
        &path,
        None,
        None,
    );
    let body: bool = serde_json::from_slice(&body).expect("Invalid response");
    println!("Received {status} {body}");
    body
}
