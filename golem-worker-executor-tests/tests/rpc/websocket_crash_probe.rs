use super::*;
use futures::{SinkExt, StreamExt};
use golem_common::model::durable_stream::{
    StreamConsumerItemValueRecord, StreamConsumerObservation,
};
use golem_test_framework::dsl::count_agent_invocation_pair_since;
use golem_test_framework::oplog::{Calls, Count, OplogRules, Terminals};
use golem_worker_executor_test_utils::InvocationSession;
use pretty_assertions::assert_eq;
use test_r::test;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::Request;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("tool_streaming_effect_caller")]
    PrecompiledComponent
);

/// How long the stall diagnostics wait for the direct replay signal.
const DIRECT_REPLAY_PROBE_TIMEOUT: Duration = Duration::from_millis(100);
/// How long the stall diagnostics wait for the oplog.
const DIAGNOSTIC_OPLOG_TIMEOUT: Duration = Duration::from_secs(2);

/// A WebSocket peer that greets the `/first` connection, forwards every binary frame it
/// receives to `writes`, and never answers otherwise.
struct Peer {
    port: u16,
    writes: mpsc::UnboundedReceiver<Vec<u8>>,
    tasks: tokio::task::JoinSet<anyhow::Result<()>>,
}

async fn start_peer() -> anyhow::Result<Peer> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (writes_tx, writes) = mpsc::unbounded_channel();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            let (socket, _) = listener.accept().await?;
            let writes_tx = writes_tx.clone();
            connections.spawn(async move {
                let mut first = false;
                let mut socket =
                    tokio_tungstenite::accept_hdr_async(socket, |request: &Request, response| {
                        first = request.uri().path() == "/first";
                        Ok(response)
                    })
                    .await?;
                if first {
                    socket.send(Message::Text("Connected".into())).await?;
                }
                while let Some(message) = socket.next().await {
                    match message {
                        Ok(Message::Binary(bytes)) => {
                            writes_tx.send(bytes.to_vec())?;
                        }
                        Ok(Message::Close(_)) | Err(_) => break,
                        _ => {}
                    }
                }
                Ok::<_, anyhow::Error>(())
            });
        }
        #[allow(unreachable_code)]
        Ok::<_, anyhow::Error>(())
    });
    Ok(Peer {
        port,
        writes,
        tasks,
    })
}

fn has_terminal(entries: &[PublicOplogEntryWithIndex], start: OplogIndex) -> bool {
    entries.call(start).terminal_count() > 0
}

/// The guest reads of input items in `entries`.
fn guest_input_reads(entries: &[PublicOplogEntryWithIndex]) -> Vec<StreamConsumerItemValueRecord> {
    stream_session_records(entries)
        .into_iter()
        .filter_map(|record| match record {
            StreamSessionRecord::ConsumerItemValue(record)
                if matches!(record.observation, StreamConsumerObservation::Guest { .. }) =>
            {
                Some(record)
            }
            _ => None,
        })
        .collect()
}

#[test]
#[timeout("60s")]
async fn effect_duplex_websocket_continuation_without_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_effect_caller")] effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    duplex_websocket_case(last_unique_id, deps, effect, false).await
}

#[test]
#[timeout("60s")]
async fn effect_duplex_websocket_continuation_with_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_effect_caller")] effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    duplex_websocket_case(last_unique_id, deps, effect, true).await
}

/// A duplex echo session over a WebSocket continues after its first item, with a simulated
/// crash after a durable receive when `crash` is set.
async fn duplex_websocket_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    effect: &PrecompiledComponent,
    crash: bool,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, effect).await?;
    let mut peer = start_peer().await?;
    let worker = executor
        .start_agent(
            &component.id,
            agent_key!(
                "ConcurrentStreamProbe",
                format!("duplex-recovery-{crash}"),
                2_f64,
                peer.port as f64
            ),
        )
        .await?;
    executor
        .wait_for_oplog(&worker, GATE_TIMEOUT, "the agent initialization", |oplog| {
            oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        })
        .await?;
    let boundary = executor.oplog_max_index(&worker).await?;

    let mut session = echo_first_item(&executor, &component, &worker, &mut peer, boundary).await?;

    // The crash, when set, comes after a durable receive; the second input continues the
    // session either way.
    let mut direct_replay_wait =
        crash.then(|| executor.signal_next_direct_replay_wait(&worker.agent_id, ""));
    if crash {
        executor.simulated_crash(&worker).await?;
    }
    session
        .send_input(1, 1, SchemaValue::String("after".to_string()))
        .await?;
    session.finish_input(1, 2).await?;
    within(SETTLE_TIMEOUT, "the terminal input ACK", async {
        loop {
            let response = session.message().await?.expect("input acknowledgement");
            match response.response {
                Some(invocation_response::Response::InputAck(ack)) => {
                    if ack.highest_contiguous_sequence == 2 {
                        break;
                    }
                }
                other => {
                    anyhow::bail!("unexpected response before terminal input ACK: {other:?}")
                }
            }
        }
        anyhow::Ok(())
    })
    .await??;

    let mut completion = SessionCompletion::default();
    let completed = within(
        GATE_TIMEOUT,
        "the session completion",
        completion.read(&mut session, &mut peer),
    )
    .await;
    if let Err(error) = &completed {
        let direct_wait = match &mut direct_replay_wait {
            Some(signal) => {
                Some(tokio::time::timeout(DIRECT_REPLAY_PROBE_TIMEOUT, signal.fired()).await)
            }
            None => None,
        };
        let entries = tokio::time::timeout(
            DIAGNOSTIC_OPLOG_TIMEOUT,
            executor.get_oplog(&worker, boundary.next()),
        )
        .await;
        let SessionCompletion {
            values,
            closed,
            finished,
        } = &completion;
        anyhow::bail!(
            "duplex completion stalled: crash={crash}, error={error}, values={values:?}, closed={closed}, finished={finished}, direct_wait={direct_wait:?}, oplog={entries:#?}"
        );
    }
    completed??;

    check_journal(
        &executor.get_oplog(&worker, OplogIndex::INITIAL).await?,
        boundary,
    );
    peer.tasks.abort_all();
    while peer.tasks.join_next().await.is_some() {}
    Ok(())
}

/// Opens the echo session, sends the first input and reads its echo, then waits until the
/// internal clock `End`, a completed receive and the guest read of the input are durable.
async fn echo_first_item(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker: &OwnedAgentId,
    peer: &mut Peer,
    boundary: OplogIndex,
) -> anyhow::Result<InvocationSession> {
    let metadata = executor.get_worker_metadata(worker).await?;
    let key = IdempotencyKey::fresh();
    let start = executor
        .invocation(component, "echo")
        .on_agent(worker)
        .allow_streams()
        .input_record(vec![stream_reference(1)])
        .idempotency_key(&key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .build()?;
    let mut session = executor.open_unvalidated_session(start).await?;
    let accepted = within(GATE_TIMEOUT, "the acceptance", session.acceptance()).await??;
    // A queued acceptance has no stream mappings yet; readiness carries them.
    within(GATE_TIMEOUT, "the readiness", session.ready(accepted)).await??;
    session
        .send_input(1, 0, SchemaValue::String("hello".to_string()))
        .await?;
    within(
        GATE_TIMEOUT,
        "the first echo and the durable crash point",
        async {
            loop {
                let response = session.message().await?.expect("first output");
                if let Some(invocation_response::Response::OutputItem(item)) = response.response {
                    assert_eq!(
                        item.value.unwrap().value,
                        Some(schema_value::Value::StringValue("hello".to_string()))
                    );
                    break;
                }
            }
            assert_eq!(peer.writes.recv().await.unwrap(), b"hello");
            // The other websocket reader remains blocked on an open peer with no input.
            loop {
                executor.commit_oplog(&worker.agent_id).await?;
                let entries = executor.get_oplog(worker, boundary.next()).await?;
                let completed_internal_clock = entries.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name.ends_with("monotonic-clock::now")
                        && start.parent_start_index.is_some()
                        && has_terminal(&entries, entry.oplog_index))
                });
                let completed_receive = entries.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::Start(start)
                    if start.function_name.ends_with("client::receive")
                        && has_terminal(&entries, entry.oplog_index))
                });
                let observed_input = !guest_input_reads(&entries).is_empty();
                if completed_internal_clock && completed_receive && observed_input {
                    break;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            anyhow::Ok(())
        },
    )
    .await??;
    Ok(session)
}

/// What the session delivered after the terminal input ACK.
#[derive(Default)]
struct SessionCompletion {
    values: Vec<Option<schema_value::Value>>,
    closed: bool,
    finished: bool,
}

impl SessionCompletion {
    /// Reads to `Finished`, then checks that the output stream ended before it with only the
    /// echo of the second input, and that the peer received that input.
    async fn read(
        &mut self,
        session: &mut InvocationSession,
        peer: &mut Peer,
    ) -> anyhow::Result<()> {
        loop {
            let response = session.message().await?.expect("session completion");
            match response.response {
                Some(invocation_response::Response::OutputItem(item)) => {
                    self.values.push(item.value.unwrap().value)
                }
                Some(invocation_response::Response::StreamEnd(end)) => {
                    assert!(matches!(
                        end.outcome.and_then(|outcome| outcome.terminal),
                        Some(stream_terminal::Terminal::Finished(_))
                    ));
                    self.closed = true;
                }
                Some(invocation_response::Response::Finished(completion)) => {
                    assert!(
                        matches!(
                            completion.outcome,
                            Some(invocation_session_completion::Outcome::Success(_))
                        ),
                        "{completion:?}"
                    );
                    self.finished = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(self.closed, "output stream must end before Finished");
        assert_eq!(
            self.values,
            vec![Some(schema_value::Value::StringValue("after".to_string()))]
        );
        assert_eq!(peer.writes.recv().await.unwrap(), b"after");
        Ok(())
    }
}

/// The session ran one invocation after `boundary`, journaled one guest read per input, and
/// settled every call; an internal clock read has no guest delivery marker.
fn check_journal(entries: &[PublicOplogEntryWithIndex], boundary: OplogIndex) {
    OplogRules::of(entries)
        .count_indexed(
            "AgentInvocationStarted after the boundary",
            Count::exactly(1),
            move |entry| {
                entry.oplog_index > boundary
                    && matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
            },
        )
        .count_indexed(
            "AgentInvocationFinished after the boundary",
            Count::exactly(1),
            move |entry| {
                entry.oplog_index > boundary
                    && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
            },
        )
        .check();
    OplogRules::of(entries)
        .calls(Calls::all())
        .each_has(Terminals::at_least(1))
        .check();

    let after_boundary: Vec<_> = entries
        .iter()
        .filter(|entry| entry.oplog_index > boundary)
        .cloned()
        .collect();
    let guest_values = guest_input_reads(&after_boundary);
    assert_eq!(
        guest_values.len(),
        2,
        "one journal record per guest input read"
    );
    assert_eq!(guest_values[0].consumer_read_ordinal, 0);
    assert_eq!(guest_values[1].consumer_read_ordinal, 1);
    assert_ne!(guest_values[0].source_offset, guest_values[1].source_offset);

    for entry in entries {
        if let PublicOplogEntry::Start(start) = &entry.entry
            && start.function_name.ends_with("monotonic-clock::now")
            && start.parent_start_index.is_some()
        {
            let call = entries.call(entry.oplog_index);
            assert!(
                call.deliveries.is_empty() && call.discards.is_empty(),
                "internal clock read must not have a guest delivery marker"
            );
        }
    }
}
