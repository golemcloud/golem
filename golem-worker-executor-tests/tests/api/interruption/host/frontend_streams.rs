use super::*;
use anyhow::{Context as _, ensure};
use futures::FutureExt;
use golem_api_grpc::proto::golem::worker::{
    ExternalToolInvocation, InputStreamItem, InvocationRequest, InvocationResponse,
    StreamDirection, StreamEnd, StreamTerminal, StreamTerminalAuthor, ToolByteStreamRole,
    input_stream_item, invocation_request, invocation_response, invocation_session_completion,
    invocation_session_result, stream_terminal,
};
use golem_common::model::agent::AgentMode;
use golem_common::model::durable_stream::StreamSessionRecord;
use golem_common::model::oplog::{OplogEntry, PublicExternalToolResult};
use golem_common::model::{InvocationRequestKey, OwnedAgentId};
use golem_common::schema::{NamedFieldType, SchemaGraph, SchemaType, TypedSchemaValue};
use golem_component_host::extraction::extract_component_metadata;
use golem_schema::proto::golem::common::Uuid as ProtoUuid;
use golem_test_framework::dsl::invocation_session::InvocationStartBuilder;
use golem_test_framework::dsl::{GATE_TIMEOUT, SETTLE_TIMEOUT, within};
use golem_test_framework::oplog::{Count, OplogRules};
use golem_worker_executor::services::oplog::{OplogOps, TEST_READ};
use golem_worker_executor::services::{HasOplog, HasOplogService};
use golem_worker_executor::workerctx::default::Context;
use golem_worker_executor_test_utils::agent_deployments_service::TestEnvironmentStateService;
use golem_worker_executor_test_utils::callers;
use std::collections::BTreeMap;
use test_r::{inherit_test_dep, test};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Streaming;

use crate::api::interruption::support::{
    QuotaHarness, QuotaSetup, Resource, check_accounting, stop_when_idle, wait_unloaded,
};

inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_provider")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_rust_caller")]
    PrecompiledComponent
);

#[test]
#[timeout("2m")]
async fn durable_native_stdin_memory_quota_preserves_accepted_session(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let environment = Arc::new(TestEnvironmentStateService::default());
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .overrides(TestExecutorOverrides {
            environment_state_service: Some(environment.clone()),
            ..Default::default()
        })
        .start(deps, last_unique_id)
        .await?;
    let original_policy_revision = quota.registry.current_limits().monthly_policy_revision;
    let executor = &quota.executor;
    let context = &quota.context;
    let provider_component = quota.store(provider).await?;
    let caller_component = quota.store(caller).await?;
    let metadata = extract_component_metadata(
        &deps
            .component_directory
            .join(format!("{}.wasm", provider.wasm_name)),
        false,
        true,
    )
    .await?;
    environment.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(
            crate::tool_streaming::support::rust_provider_deployment(
                context.account_id,
                &provider_component,
                metadata.tools,
            )
            .bound_to("ToolStreamingCaller")
            .build(),
        ),
    );
    let id = executor
        .start_agent(
            &caller_component.id,
            agent_key!("ToolStreamingCaller", "monthly-quiet-stdin"),
        )
        .await?;
    wait_for_invocation_pair(executor, &id.agent_id, OplogIndex::INITIAL).await?;
    let worker = executor
        .production_active_agent(&id.clone())
        .await
        .unwrap()
        .primary();
    stop_when_idle(&worker, "caller idle teardown").await?;
    let fingerprint = executor.get_worker_metadata(&id).await?.fingerprint;
    let key = IdempotencyKey::fresh();
    let request_key = InvocationRequestKey::external(executor.idempotency_scope(), Some(&key));
    let stored_key = executor
        .finalized_invocation_key(&id.agent_id, &request_key, "tool:streaming/run")
        .await?;
    let mut result_wait = crate::invocation_waits::result_wait(&id.agent_id, &stored_key);
    let input = TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::record(vec![NamedFieldType {
            name: "mode".into(),
            body: SchemaType::string(),
            metadata: Default::default(),
        }])),
        SchemaValue::Record {
            fields: vec![SchemaValue::String("echo".into())],
        },
    );
    let start = InvocationStartBuilder::for_tool(
        &caller_component,
        ExternalToolInvocation {
            tool_name: "streaming".into(),
            command_path: vec!["run".into()],
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            stdin: true,
            stdout: true,
            stderr: false,
            fresh_owner: false,
            expected_deployment_revision: None,
            refuse_provisioned_files: false,
            env_overlay: Default::default(),
            admitted_activation: None,
        },
        executor.auth_ctx(),
    )
    .on_agent(&id)
    .idempotency_key(&key)
    .idempotency_scope(executor.idempotency_scope())
    .with_request_key()
    .caller(callers::account(context.account_id))
    .component_owner()
    .expect_fingerprint(fingerprint.0)
    .fresh_attempt()
    .build()?;
    let (sender, receiver) = mpsc::channel(8);
    sender
        .send(InvocationRequest {
            request: Some(invocation_request::Request::Start(start)),
        })
        .await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = responses
        .message()
        .await?
        .context("native stdin session acceptance")?;
    let Some(invocation_response::Response::Accepted(accepted)) = response.response else {
        anyhow::bail!("session rejected: {response:?}");
    };
    let mapping = accepted
        .stream_mappings
        .iter()
        .find(|mapping| mapping.tool_byte_stream_role == Some(ToolByteStreamRole::Stdin as i32))
        .context("stdin mapping")?;
    let stdin_id = mapping.transport_stream_id;
    let durable_stream_id = mapping.handle.as_ref().unwrap().stream_id;
    within(
        GATE_TIMEOUT,
        "session startup requests complete before quota exhaustion",
        result_wait.entered(),
    )
    .await??;
    let mut session = QuietStdinSession {
        quota,
        id,
        worker,
        key,
        sender,
        responses,
        epoch: accepted.epoch,
        stdin_id,
        durable_stream_id,
    };
    let stopped = session.stop_with_quiet_stdin().await?;
    let bytes = vec![17, 255];
    session.send_stdin_after_release(&bytes).await?;
    session.grant_and_resume(original_policy_revision).await?;
    session.continue_session(&bytes).await?;
    session.check_stopped_prefix(&stopped).await?;
    session.print_committed_oplog().await
}

/// An accepted native stdin session of a durable tool invocation whose stdin has sent nothing.
struct QuietStdinSession {
    id: OwnedAgentId,
    worker: Arc<Worker<Context>>,
    key: IdempotencyKey,
    sender: mpsc::Sender<InvocationRequest>,
    responses: Streaming<InvocationResponse>,
    epoch: u64,
    stdin_id: u64,
    durable_stream_id: Option<ProtoUuid>,
    /// Last, so that the executor drops after the worker and the session.
    quota: QuotaHarness,
}

/// The raw oplog that the quota stop left.
struct StoppedPrefix {
    tip: OplogIndex,
    entries: BTreeMap<OplogIndex, OplogEntry>,
}

impl QuietStdinSession {
    /// Exhausts the memory quota while stdin is quiet; the agent suspends and unloads with no
    /// cancelled call.
    async fn stop_with_quiet_stdin(&self) -> anyhow::Result<StoppedPrefix> {
        let quota = &self.quota;
        let id = &self.id;
        let worker = &self.worker;
        quota
            .limits
            .initialize_account(quota.context.account_id)
            .await?;
        let refresh = quota.exhaust().await?;
        quota
            .executor
            .wait_for_status(id, AgentStatus::Suspended, GATE_TIMEOUT)
            .await?;
        within(
            GATE_TIMEOUT,
            "accepted stdin quota stop establishment",
            worker.join_accepted_stops_for_test(),
        )
        .await??;
        wait_unloaded(worker, "physical unload with quiet stdin").await?;
        worker.join_accepted_stops_for_test().await?;
        worker.retained_cleanup_for_test().await?;
        refresh.await?;
        let stopped = quota.executor.get_oplog(id, OplogIndex::INITIAL).await?;
        OplogRules::of(&stopped)
            .count("Cancelled", Count::exactly(0), |entry| {
                matches!(entry, PublicOplogEntry::Cancelled(_))
            })
            .ensure()?;
        let tip = worker.oplog().current_oplog_index().await;
        let entries = worker
            .oplog()
            .read_exact(TEST_READ, OplogIndex::INITIAL, tip.as_u64())
            .await?;
        eprintln!(
            "STDIN_STOPPED key={:?} stream={} durable_stream={:?} epoch={} worker={}",
            self.key,
            self.stdin_id,
            self.durable_stream_id,
            self.epoch,
            Arc::as_ptr(worker) as usize,
        );
        Ok(StoppedPrefix { tip, entries })
    }

    /// Keeps the same accepted session and key, and submits the first stdin bytes and the end
    /// of stdin only after the physical release.
    async fn send_stdin_after_release(&self, bytes: &[u8]) -> anyhow::Result<()> {
        self.sender
            .send(InvocationRequest {
                request: Some(invocation_request::Request::InputItem(InputStreamItem {
                    transport_stream_id: self.stdin_id,
                    sequence: 0,
                    payload: Some(input_stream_item::Payload::PackedU8(bytes.to_vec())),
                    durable_stream_id: self.durable_stream_id,
                    epoch: self.epoch,
                })),
            })
            .await?;
        self.sender
            .send(InvocationRequest {
                request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                    transport_stream_id: self.stdin_id,
                    producer_sequence: bytes.len() as u64,
                    direction: StreamDirection::Input as i32,
                    authored_by: StreamTerminalAuthor::Guest as i32,
                    outcome: Some(StreamTerminal {
                        terminal: Some(stream_terminal::Terminal::Finished(Default::default())),
                    }),
                    durable_stream_id: self.durable_stream_id,
                    epoch: self.epoch,
                    ..Default::default()
                })),
            })
            .await?;
        Ok(())
    }

    /// Grants the start policy again, checks the account usage at the original revision, and
    /// resumes the agent.
    async fn grant_and_resume(&self, original_policy_revision: u64) -> anyhow::Result<()> {
        let quota = &self.quota;
        quota.set_policy(quota.policy.clone()).await?.await?;
        // Account-level evidence; the saved revision also includes warm-constructor usage.
        check_accounting(
            &quota.registry.applied_updates(),
            quota.resource,
            true,
            original_policy_revision,
            quota.policy.period,
        )?;
        quota.executor.resume(&self.id, false).await
    }

    /// The same session continues: the tool echoes the stdin bytes once and finishes with one
    /// successful result.
    async fn continue_session(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        let mut output = Vec::new();
        let mut results = 0;
        let mut receipts = Vec::new();
        let responses = &mut self.responses;
        let continuation = within(SETTLE_TIMEOUT, "ordinary same-key native stdin continuation", async {
            while let Some(response) = responses.message().await? {
                let receipt = match response.response.as_ref() {
                    Some(invocation_response::Response::InputAck(ack)) => format!(
                        "InputAck stream={} durable_stream={:?} epoch={} sequence={} count={} offset={:?}",
                        ack.transport_stream_id, ack.durable_stream_id, ack.epoch,
                        ack.highest_contiguous_sequence, ack.logical_item_count, ack.resulting_offset,
                    ),
                    Some(invocation_response::Response::OutputItem(item)) => format!(
                        "OutputItem stream={} durable_stream={:?} epoch={} sequence={} count={} packed_bytes={} offset={:?}",
                        item.transport_stream_id, item.durable_stream_id, item.epoch,
                        item.producer_sequence, item.logical_item_count, item.packed_u8.len(), item.durable_offset,
                    ),
                    Some(invocation_response::Response::StreamEnd(end)) => format!(
                        "StreamEnd stream={} durable_stream={:?} epoch={} sequence={} offset={:?} outcome={:?}",
                        end.transport_stream_id, end.durable_stream_id, end.epoch,
                        end.producer_sequence, end.durable_offset, end.outcome,
                    ),
                    Some(invocation_response::Response::Result(result)) => format!(
                        "Result agent={:?} key={:?} fingerprint={:?} index={:?} tool_result={}",
                        result.agent_id, result.idempotency_key, result.agent_fingerprint, result.oplog_index,
                        matches!(result.result, Some(invocation_session_result::Result::ToolResult(_))),
                    ),
                    Some(invocation_response::Response::Finished(finished)) => format!(
                        "Finished success={}",
                        matches!(finished.outcome, Some(invocation_session_completion::Outcome::Success(_))),
                    ),
                    other => format!("Other kind={:?}", other.map(std::mem::discriminant)),
                };
                receipts.push(receipt);
                match response.response {
                    Some(invocation_response::Response::OutputItem(item)) => {
                        output.extend(item.packed_u8)
                    }
                    Some(invocation_response::Response::StreamEnd(end)) => {
                        assert!(matches!(end.outcome.and_then(|outcome| outcome.terminal), Some(stream_terminal::Terminal::Finished(_))));
                    }
                    Some(invocation_response::Response::Result(result)) => {
                        let Some(invocation_session_result::Result::ToolResult(result)) = result.result
                        else {
                            anyhow::bail!("wrong result");
                        };
                        let result: PublicExternalToolResult =
                            result.try_into().map_err(anyhow::Error::msg)?;
                        ensure!(
                            matches!(result, PublicExternalToolResult::Success(_)),
                            "{result:?}"
                        );
                        results += 1;
                    }
                    Some(invocation_response::Response::InputAck(_)) => {}
                    Some(invocation_response::Response::Finished(finished)) => {
                        ensure!(matches!(
                            finished.outcome,
                            Some(invocation_session_completion::Outcome::Success(_))
                        ));
                        break;
                    }
                    other => anyhow::bail!("unexpected resumed session response: {other:?}"),
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
        for (order, receipt) in receipts.iter().enumerate() {
            eprintln!("STDIN_SESSION_RECEIPT order={order} {receipt}");
        }
        eprintln!(
            "STDIN_CONTINUATION timeout={} inner_error={} output_bytes={} results={} worker={} loaded={:?}",
            continuation.is_err(),
            matches!(&continuation, Ok(Err(_))),
            output.len(),
            results,
            Arc::as_ptr(&self.worker) as usize,
            self.worker.is_loaded().now_or_never(),
        );
        if !matches!(&continuation, Ok(Ok(()))) || results != 1 || output != bytes {
            eprintln!(
                "STDIN_COMMITTED_INSPECTION unavailable=true reason=continuation_or_original_result_oracle_failed"
            );
        }
        continuation??;
        ensure!(results == 1 && output == bytes);
        Ok(())
    }

    /// The continuation keeps every raw entry that the stop left.
    async fn check_stopped_prefix(&self, stopped: &StoppedPrefix) -> anyhow::Result<()> {
        // Compare typed raw entries, not serialized public span-attribute arrays.
        ensure!(
            self.worker
                .oplog()
                .read_exact(TEST_READ, OplogIndex::INITIAL, stopped.tip.as_u64())
                .await?
                == stopped.entries
        );
        Ok(())
    }

    /// Prints the committed oplog entries of the agent, for the diagnosis of a failed run.
    async fn print_committed_oplog(&self) -> anyhow::Result<()> {
        let owned = self.id.clone();
        let worker = &self.worker;
        let service = worker.oplog_service();
        let tip = service.get_last_index(&owned, AgentMode::Durable).await?;
        let committed = service
            .read_exact(
                TEST_READ,
                &owned,
                AgentMode::Durable,
                OplogIndex::INITIAL,
                tip.as_u64(),
            )
            .await?;
        let oplog = worker.oplog();
        for (index, entry) in committed {
            match entry {
                OplogEntry::AgentInvocationStarted {
                    invocation_id: idempotency_key,
                    ..
                } => eprintln!(
                    "STDIN_COMMITTED index={index} kind=AgentInvocationStarted key={idempotency_key:?}"
                ),
                OplogEntry::AgentInvocationFinished { method_name, .. } => eprintln!(
                    "STDIN_COMMITTED index={index} kind=AgentInvocationFinished method={method_name:?}"
                ),
                OplogEntry::Start {
                    parent_start_index,
                    function_name,
                    invocation_id,
                    ..
                } => eprintln!(
                    "STDIN_COMMITTED index={index} kind=Start parent={parent_start_index:?} function={function_name} invocation_id={invocation_id:?}"
                ),
                OplogEntry::End { start_index, .. } => {
                    eprintln!("STDIN_COMMITTED index={index} kind=End start={start_index}")
                }
                OplogEntry::Cancelled { start_index, .. } => {
                    eprintln!("STDIN_COMMITTED index={index} kind=Cancelled start={start_index}")
                }
                OplogEntry::StreamItems { record, .. } => {
                    match oplog.download_payload(record).await {
                        Ok(record) => eprintln!(
                            "STDIN_COMMITTED index={index} kind=StreamItems stream={:?} sequence={} count={} offsets={:?}",
                            record.stream_id,
                            record.first_sequence,
                            record.payload.logical_item_count(),
                            record.offsets,
                        ),
                        Err(_) => eprintln!(
                            "STDIN_COMMITTED index={index} kind=StreamItems payload_inspection_failed=true"
                        ),
                    }
                }
                OplogEntry::StreamTerminal { record, .. } => {
                    match oplog.download_payload(record).await {
                        Ok(record) => eprintln!(
                            "STDIN_COMMITTED index={index} kind=StreamTerminal stream={:?} sequence={} offset={:?} authored_by={:?} terminal={:?}",
                            record.stream_id,
                            record.sequence,
                            record.offset,
                            record.authored_by,
                            record.terminal,
                        ),
                        Err(_) => eprintln!(
                            "STDIN_COMMITTED index={index} kind=StreamTerminal payload_inspection_failed=true"
                        ),
                    }
                }
                OplogEntry::StreamSession { record, .. } => {
                    match oplog.download_payload(record).await {
                        Ok(record) => match record {
                            StreamSessionRecord::Prepared(record) => eprintln!(
                                "STDIN_COMMITTED index={index} kind=Prepared key={:?} mappings={}",
                                record.session_key,
                                record.stream_mappings.len(),
                            ),
                            StreamSessionRecord::InputHighWater(record) => eprintln!(
                                "STDIN_COMMITTED index={index} kind=InputHighWater key={:?} stream={:?} epoch={} sequence={} count={} high_water={:?}",
                                record.session_key,
                                record.stream_id,
                                record.epoch,
                                record.first_sequence,
                                record.payload.logical_item_count(),
                                record.high_water,
                            ),
                            StreamSessionRecord::ConsumerItemValue(record) => eprintln!(
                                "STDIN_COMMITTED index={index} kind=ConsumerItemValue key={:?} reader={:?} ordinal={} count={} offset={:?}",
                                record.session_key,
                                record.reader_id,
                                record.consumer_read_ordinal,
                                record.logical_item_count(),
                                record.source_offset,
                            ),
                            StreamSessionRecord::ConsumerTerminal(record) => eprintln!(
                                "STDIN_COMMITTED index={index} kind=ConsumerTerminal key={:?} reader={:?} ordinal={} offset={:?}",
                                record.session_key,
                                record.reader_id,
                                record.consumer_read_ordinal,
                                record.source_offset,
                            ),
                            StreamSessionRecord::RemoteResult(record) => eprintln!(
                                "STDIN_COMMITTED index={index} kind=InvocationResult key={:?}",
                                record.session_key,
                            ),
                            StreamSessionRecord::Finished(record) => eprintln!(
                                "STDIN_COMMITTED index={index} kind=Finished key={:?} success={}",
                                record.session_key,
                                record.result.is_ok(),
                            ),
                            record => eprintln!(
                                "STDIN_COMMITTED index={index} kind=OtherSession discriminant={:?} key={:?}",
                                std::mem::discriminant(&record),
                                record.local_session_key(),
                            ),
                        },
                        Err(_) => eprintln!(
                            "STDIN_COMMITTED index={index} kind=StreamSession payload_inspection_failed=true"
                        ),
                    }
                }
                entry => eprintln!(
                    "STDIN_COMMITTED index={index} kind=Other discriminant={:?}",
                    std::mem::discriminant(&entry)
                ),
            }
        }
        Ok(())
    }
}
