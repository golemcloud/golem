//! A caller that streams the input of an RPC call waits for a timer before each item, so its
//! history interleaves the items with completions that only its own replay consumes. Whatever
//! rebuilds the caller, its replay must take the items again to reach the rest of its history.

use super::guest_invocation_handles::{ends_of, started, starts_of};
use super::*;
use golem_common::model::oplog::OplogPayload;
use golem_test_framework::dsl::UpdateCounts;
use golem_worker_executor_test_utils::{EmulatedWorkerService, WorkerServiceOptions};
use pretty_assertions::assert_eq;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);

const AWAITED_CALL: &str = "golem::rpc::wasm-rpc::invoke_and_await";
const PROMISE_WAIT: &str = "golem::api::get_promise_result";
/// The items that the sender writes, with a timer before each.
const ITEMS: [u32; 3] = [31, 7, 202];

/// A `TimedInputSender` and the `TimedInputReader` of the same name that it calls.
struct TimedCall {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    sender_key: ParsedAgentKey,
    sender: OwnedAgentId,
    reader_key: ParsedAgentKey,
    reader: OwnedAgentId,
    /// Holds the result of the reader.
    reader_gate: PromiseId,
}

type PendingCall = tokio::task::JoinHandle<anyhow::Result<AgentResult>>;

impl TimedCall {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        fixture: &PrecompiledComponent,
        name: &str,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let ExecutorTest {
            executor,
            component,
            ..
        } = ExecutorTest::start_with_overrides(deps, last_unique_id, fixture, overrides).await?;
        let sender_key = agent_key!("TimedInputSender", name);
        let reader_key = agent_key!("TimedInputReader", name);
        let sender = executor
            .start_agent(&component.id, sender_key.clone())
            .await?;
        let reader = executor
            .start_agent(&component.id, reader_key.clone())
            .await?;
        let reader_gate = executor
            .invoke_and_await_typed(&component, &reader_key, "create_gate", data_value!())
            .await?;
        Ok(Self {
            executor,
            component,
            sender_key,
            sender,
            reader_key,
            reader,
            reader_gate,
        })
    }

    /// Creates a promise that the sender awaits.
    async fn sender_gate(&self) -> anyhow::Result<PromiseId> {
        self.executor
            .invoke_and_await_typed(
                &self.component,
                &self.sender_key,
                "create_gate",
                data_value!(),
            )
            .await
    }

    fn send(&self, pause: Option<PromiseId>, after: Option<PromiseId>) -> PendingCall {
        self.executor.spawn_invoke_and_await(
            &self.component,
            &self.sender_key,
            "send",
            data_value!(self.reader_gate.clone(), pause, after),
        )
    }

    fn send_with_key(&self, key: &IdempotencyKey) -> PendingCall {
        self.executor.spawn_invoke_and_await_with_key(
            &self.component,
            &self.sender_key,
            key,
            "send",
            data_value!(
                self.reader_gate.clone(),
                None::<PromiseId>,
                None::<PromiseId>
            ),
        )
    }

    async fn open(&self, gate: &PromiseId) -> anyhow::Result<()> {
        self.executor
            .complete_promise(
                &self.executor.context.default_environment_id,
                gate,
                Vec::new(),
            )
            .await
    }

    /// Waits until the sender recorded `count` items of its input.
    async fn sender_recorded(&self, count: usize) -> anyhow::Result<()> {
        self.executor
            .wait_for_committed_oplog(
                &self.sender,
                SETTLE_TIMEOUT,
                format!("{count} recorded input items"),
                |oplog| SentInput::read(oplog).is_ok_and(|input| input.items.len() == count),
            )
            .await?;
        Ok(())
    }

    fn spawn_send_and_drop(
        &self,
        ephemeral: bool,
        key: &IdempotencyKey,
        drop_call: &PromiseId,
        after: &PromiseId,
    ) -> PendingCall {
        self.executor.spawn_invoke_and_await_with_key(
            &self.component,
            &self.sender_key,
            key,
            "send_and_drop",
            data_value!(
                ephemeral,
                self.reader_gate.clone(),
                drop_call.clone(),
                after.clone()
            ),
        )
    }

    /// Starts `send_and_drop`, and drops the call once the sender recorded both items. Returns
    /// when the sender withdrew its input and only awaits `after`.
    async fn send_and_drop(
        &self,
        ephemeral: bool,
        key: &IdempotencyKey,
        drop_call: &PromiseId,
        after: &PromiseId,
    ) -> anyhow::Result<PendingCall> {
        let sent = self.spawn_send_and_drop(ephemeral, key, drop_call, after);
        self.sender_recorded(2).await?;
        self.open(drop_call).await?;
        // The writer and the method both await `after`, beside the wait for `drop_call`.
        self.executor
            .wait_for_committed_oplog(
                &self.sender,
                SETTLE_TIMEOUT,
                "the sender to wait after the drop",
                |oplog| {
                    SentInput::read(oplog).is_ok_and(|input| !input.terminals.is_empty())
                        && starts_of(oplog, PROMISE_WAIT).len() == 3
                },
            )
            .await?;
        Ok(sent)
    }

    /// Checks that the sender cancelled its call and recorded `items` and one terminal in
    /// `before`, and that it still has that history and no other item or terminal.
    async fn check_dropped_input_kept(
        &self,
        before: &[PublicOplogEntryWithIndex],
        items: &[u32],
    ) -> anyhow::Result<()> {
        let call = starts_of(before, AWAITED_CALL)[0];
        assert!(
            before.iter().any(|entry| matches!(&entry.entry,
                PublicOplogEntry::Cancelled(cancelled) if cancelled.start_index == call)),
            "the sender dropped the call"
        );
        let input = SentInput::read(before)?;
        let items = items.iter().copied().map(SchemaValue::U32);
        assert_eq!(input.items, (0..).zip(items).collect::<Vec<_>>());
        assert_eq!(input.terminals.len(), 1);
        let oplog = self
            .executor
            .get_oplog(&self.sender, OplogIndex::INITIAL)
            .await?;
        assert_eq!(oplog[..before.len()], *before);
        assert_eq!(SentInput::read(&oplog)?, input);
        Ok(())
    }

    /// Runs `send` with `key` to its result, and gives the index of the `End` of its call in the
    /// history of the sender. The delivery of the result to the guest comes after it.
    async fn end_of_completed_send(&self, key: &IdempotencyKey) -> anyhow::Result<OplogIndex> {
        let sent = self.send_with_key(key);
        self.open(&self.reader_gate).await?;
        within(RESULT_TIMEOUT, "the result of the sender", sent).await???;
        let oplog = self
            .executor
            .get_oplog(&self.sender, OplogIndex::INITIAL)
            .await?;
        Ok(end_of(&oplog, starts_of(&oplog, AWAITED_CALL)[0]))
    }

    /// Updates the sender to a new revision of its component, which replays its history.
    async fn update_sender(&self, fixture: &PrecompiledComponent) -> anyhow::Result<()> {
        let newer = self
            .executor
            .update_component(&self.component.id, &fixture.wasm_name)
            .await?;
        self.executor
            .auto_update_worker(&self.sender, newer.revision, false)
            .await?;
        self.executor
            .wait_for_update_counts(&self.sender, UpdateCounts::new(0, 1, 0), SETTLE_TIMEOUT)
            .await?;
        Ok(())
    }

    async fn revert_sender_to(&self, cut: OplogIndex) -> anyhow::Result<()> {
        self.executor
            .revert(
                &self.sender,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: cut,
                }),
            )
            .await
    }

    /// The history of the sender without the entries that its revert to `cut` removed.
    async fn oplog_without_reverted(
        &self,
        cut: OplogIndex,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        let mut oplog = self
            .executor
            .get_oplog(&self.sender, OplogIndex::INITIAL)
            .await?;
        let revert = oplog
            .iter()
            .find(|entry| matches!(entry.entry, PublicOplogEntry::Revert(_)))
            .expect("the sender was reverted")
            .oplog_index;
        oplog.retain(|entry| entry.oplog_index <= cut || entry.oplog_index > revert);
        Ok(oplog)
    }

    /// Starts `send_beyond_result`, and returns when the sender received the result.
    async fn send_beyond_result(&self, after: Option<PromiseId>) -> anyhow::Result<PendingCall> {
        let sent = self.executor.spawn_invoke_and_await(
            &self.component,
            &self.sender_key,
            "send_beyond_result",
            data_value!(after),
        );
        self.executor
            .wait_for_committed_oplog(
                &self.sender,
                SETTLE_TIMEOUT,
                "the sender to receive the result",
                received_result,
            )
            .await?;
        Ok(sent)
    }

    fn send_to_ephemeral(&self, after: Option<PromiseId>) -> PendingCall {
        self.executor.spawn_invoke_and_await(
            &self.component,
            &self.sender_key,
            "send_to_ephemeral",
            data_value!(self.reader_gate.clone(), after),
        )
    }

    /// Checks that the sender recorded each of `items` once, followed by one `Finished`.
    async fn check_items_recorded_once(&self, items: [SchemaValue; 3]) -> anyhow::Result<()> {
        let oplog = self
            .executor
            .get_oplog(&self.sender, OplogIndex::INITIAL)
            .await?;
        assert_eq!(SentInput::read(&oplog)?, SentInput::finished(items));
        Ok(())
    }

    /// The result of the invocation `sent` of the sender, which must have been loaded again since
    /// it had `loads` loads.
    async fn result_after_reload<T: FromSchema>(
        &self,
        sent: PendingCall,
        loads: usize,
    ) -> anyhow::Result<T> {
        let result = async {
            within(RESULT_TIMEOUT, "the result of the rebuilt sender", sent)
                .await???
                .into_typed()
        }
        .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                let oplog = self
                    .executor
                    .get_oplog(&self.sender, OplogIndex::INITIAL)
                    .await?;
                anyhow::bail!(
                    "{error:#}; the sender recorded {:?} in: {}",
                    SentInput::read(&oplog)?,
                    oplog.describe()
                );
            }
        };
        anyhow::ensure!(self.loads() > loads, "the sender was not loaded again");
        Ok(result)
    }

    fn loads(&self) -> usize {
        self.executor.instance_load_count(&self.sender.agent_id)
    }

    /// Checks that the reader ran `read` once and read `ITEMS`, and that the sender recorded
    /// each of them once, followed by one `Finished`.
    async fn check_input_crossed_once(&self) -> anyhow::Result<()> {
        let oplog = self
            .executor
            .get_oplog(&self.sender, OplogIndex::INITIAL)
            .await?;
        self.check_read_once(&oplog).await
    }

    /// As [`Self::check_input_crossed_once`], for a sender with the history `sender_oplog`.
    async fn check_read_once(
        &self,
        sender_oplog: &[PublicOplogEntryWithIndex],
    ) -> anyhow::Result<()> {
        let inputs = self
            .executor
            .invoke_and_await_typed::<Vec<Vec<u32>>>(
                &self.component,
                &self.reader_key,
                "inputs",
                data_value!(),
            )
            .await?;
        assert_eq!(
            inputs,
            vec![ITEMS.to_vec()],
            "the reader reads each item once"
        );
        let reader_oplog = self
            .executor
            .get_oplog(&self.reader, OplogIndex::INITIAL)
            .await?;
        assert_eq!(started(&reader_oplog, "read").len(), 1);

        assert_eq!(
            SentInput::read(sender_oplog)?,
            SentInput::finished(ITEMS.map(SchemaValue::U32)),
            "the sender records each item once"
        );
        Ok(())
    }
}

/// The records of the one stream that a sender produced, in oplog order.
#[derive(Debug, PartialEq)]
struct SentInput {
    items: Vec<(u64, SchemaValue)>,
    terminals: Vec<(u64, StreamTerminal)>,
}

impl SentInput {
    fn finished(items: [SchemaValue; 3]) -> Self {
        Self {
            items: (0..).zip(items).collect(),
            terminals: vec![(3, StreamTerminal::Finished)],
        }
    }

    fn read(oplog: &[PublicOplogEntryWithIndex]) -> anyhow::Result<Self> {
        let mut streams = HashSet::new();
        let mut input = Self {
            items: Vec::new(),
            terminals: Vec::new(),
        };
        for entry in oplog {
            match &entry.entry {
                PublicOplogEntry::StreamItems(params) => {
                    let record = StreamItemsRecord::from_value(params.record.value())
                        .map_err(anyhow::Error::msg)?;
                    streams.insert(record.stream_id);
                    let values = match record.payload {
                        StreamItemsPayload::Values(values) => values
                            .iter()
                            .map(|value| decode_input_value(value))
                            .collect::<anyhow::Result<Vec<_>>>()?,
                        StreamItemsPayload::PackedU8(bytes) => {
                            bytes.into_iter().map(SchemaValue::U8).collect()
                        }
                    };
                    input.items.extend((record.first_sequence..).zip(values));
                }
                PublicOplogEntry::StreamTerminal(params) => {
                    let record = StreamTerminalRecord::from_value(params.record.value())
                        .map_err(anyhow::Error::msg)?;
                    streams.insert(record.stream_id);
                    input.terminals.push((record.sequence, record.terminal));
                }
                _ => {}
            }
        }
        anyhow::ensure!(streams.len() <= 1, "the sender produced several streams");
        Ok(input)
    }
}

/// Whether the guest received the result of its call.
fn received_result(oplog: &[PublicOplogEntryWithIndex]) -> bool {
    let calls = starts_of(oplog, AWAITED_CALL);
    oplog.iter().any(|entry| {
        matches!(&entry.entry, PublicOplogEntry::CompletionDelivered(delivered)
            if calls.contains(&delivered.start_index))
    })
}

/// The index of the `End` of the call that started at `start`.
fn end_of(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) -> OplogIndex {
    oplog
        .iter()
        .find(
            |entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start),
        )
        .expect("the call completed")
        .oplog_index
}

/// Crashes the sender while `held` holds it, and lets it go.
async fn crash_while_held<T>(call: &TimedCall, held: T) -> anyhow::Result<()> {
    let crashed = call
        .executor
        .signal_simulated_crash(&call.sender.agent_id)
        .await?;
    drop(held);
    within(SETTLE_TIMEOUT, "the crash of the sender", crashed).await?
}

fn session_record(entry: &OplogEntry) -> Option<&StreamSessionRecord> {
    let OplogEntry::StreamSession { record, .. } = entry else {
        return None;
    };
    match record {
        OplogPayload::Inline(record) => Some(record),
        OplogPayload::SerializedInline { cached, .. } | OplogPayload::External { cached, .. } => {
            cached.as_deref()
        }
    }
}

/// The sender waits for the result longer than `rpc_suspend_after`, so it suspends and unloads.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_suspends_after_its_input_ended_gets_the_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-suspended",
        TestExecutorOverrides::configured(fast_rpc_suspension),
    )
    .await?;
    let loads = call.loads();
    let sent = call.send(None, None);
    call.executor
        .wait_for_suspended_unload(&call.sender, SUSPEND_UNLOAD_TIMEOUT)
        .await?;
    let suspended = SentInput::read(&call.executor.committed_oplog(&call.sender).await?)?;
    assert_eq!(suspended.terminals, vec![(3, StreamTerminal::Finished)]);

    call.open(&call.reader_gate).await?;

    assert_eq!(
        call.result_after_reload::<Vec<u32>>(sent, loads).await?,
        ITEMS
    );
    call.check_input_crossed_once().await
}

/// The sender crashes between two items. The rebuilt sender writes only the missing one.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_crashes_between_two_items_sends_the_rest(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-between-items",
        TestExecutorOverrides::default(),
    )
    .await?;
    let pause = call.sender_gate().await?;
    let loads = call.loads();
    let sent = call.send(Some(pause.clone()), None);
    call.sender_recorded(2).await?;

    call.executor.simulated_crash(&call.sender).await?;
    call.open(&pause).await?;
    call.open(&call.reader_gate).await?;

    assert_eq!(
        call.result_after_reload::<Vec<u32>>(sent, loads).await?,
        ITEMS
    );
    call.check_input_crossed_once().await
}

/// The sender is updated while the reader holds the result.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_is_updated_while_it_awaits_the_result_gets_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-updated-awaiting",
        TestExecutorOverrides::default(),
    )
    .await?;
    let loads = call.loads();
    let sent = call.send(None, None);
    call.sender_recorded(ITEMS.len()).await?;

    call.update_sender(fixture).await?;
    call.open(&call.reader_gate).await?;

    assert_eq!(
        call.result_after_reload::<Vec<u32>>(sent, loads).await?,
        ITEMS
    );
    call.check_input_crossed_once().await
}

/// The sender crashes after it recorded the result of the call and before the guest received it.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_crashes_before_the_result_is_delivered_gets_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-undelivered",
        TestExecutorOverrides::default(),
    )
    .await?;
    let key = IdempotencyKey::fresh();
    let sent = call.send_with_key(&key);
    call.sender_recorded(ITEMS.len()).await?;
    let mut result = call
        .executor
        .gate_next_rpc_commit(&call.sender.agent_id, RpcCheckpoint::End)
        .await;
    call.open(&call.reader_gate).await?;
    within(GATE_TIMEOUT, "the recorded result", result.committed()).await?;
    let oplog = call
        .executor
        .get_oplog(&call.sender, OplogIndex::INITIAL)
        .await?;
    let start = starts_of(&oplog, AWAITED_CALL)[0];
    assert_eq!(ends_of(&oplog, start), 1);
    assert!(
        !oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::CompletionDelivered(delivered) if delivered.start_index == start)),
        "the result was already delivered"
    );

    result.abort_return();
    sent.abort();
    let _ = sent.await;
    drop(result);
    call.executor = call.executor.restart(Teardown::Drop).await?;
    let sent = call.send_with_key(&key);

    // The new executor counts its loads from zero.
    assert_eq!(call.result_after_reload::<Vec<u32>>(sent, 0).await?, ITEMS);
    call.check_input_crossed_once().await
}

/// The sender crashes after it received the result, while it waits for something else.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_crashes_after_the_result_replays_its_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-completed",
        TestExecutorOverrides::default(),
    )
    .await?;
    let after = call.sender_gate().await?;
    let loads = call.loads();
    let sent = call.send(None, Some(after.clone()));
    call.open(&call.reader_gate).await?;
    // The method awaits `after` once the call returned, which is its first promise wait.
    call.executor
        .wait_for_committed_oplog(
            &call.sender,
            SETTLE_TIMEOUT,
            "the sender to wait after the result",
            |oplog| !starts_of(oplog, PROMISE_WAIT).is_empty(),
        )
        .await?;

    call.executor.simulated_crash(&call.sender).await?;
    call.open(&after).await?;

    assert_eq!(
        call.result_after_reload::<Vec<u32>>(sent, loads).await?,
        ITEMS
    );
    call.check_input_crossed_once().await
}

/// The sender crashes after it dropped the call, with items in its history from before the drop.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_crashes_after_it_dropped_the_call_replays_its_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-dropped",
        TestExecutorOverrides::default(),
    )
    .await?;
    let drop_call = call.sender_gate().await?;
    let after = call.sender_gate().await?;
    let loads = call.loads();
    let sent = call
        .send_and_drop(false, &IdempotencyKey::fresh(), &drop_call, &after)
        .await?;
    let before = call.executor.committed_oplog(&call.sender).await?;

    call.executor.simulated_crash(&call.sender).await?;
    call.open(&after).await?;

    call.result_after_reload::<()>(sent, loads).await?;
    call.check_dropped_input_kept(&before, &ITEMS[..2]).await
}

/// The sender drops the call while the append of the entry that `held_at` matches is held, which
/// is before the dispatch of the call. That withdraws the input as a later drop does, so the
/// replay ends the pending write as well.
async fn check_drop_before_dispatch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    name: &str,
    held_at: fn(&OplogEntry) -> bool,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        name,
        TestExecutorOverrides::default(),
    )
    .await?;
    let drop_call = call.sender_gate().await?;
    let after = call.sender_gate().await?;
    let mut held = call
        .executor
        .gate_after_next_append(&call.sender.agent_id, held_at)
        .await;
    let loads = call.loads();
    let sent = call.spawn_send_and_drop(false, &IdempotencyKey::fresh(), &drop_call, &after);
    within(GATE_TIMEOUT, "the held append", held.entered()).await?;
    call.open(&drop_call).await?;
    let waits = |count| {
        move |oplog: &[PublicOplogEntryWithIndex]| starts_of(oplog, PROMISE_WAIT).len() == count
    };
    call.executor
        .wait_for_committed_oplog(&call.sender, SETTLE_TIMEOUT, "the drop", waits(2))
        .await?;
    drop(held);
    // The writer awaits `after` too, once its pending write ended.
    let before = call
        .executor
        .wait_for_committed_oplog(&call.sender, SETTLE_TIMEOUT, "the refused write", waits(3))
        .await?;

    call.executor.simulated_crash(&call.sender).await?;
    call.open(&after).await?;

    call.result_after_reload::<()>(sent, loads).await?;
    call.check_dropped_input_kept(&before, &[]).await
}

/// The mapping of the input is recorded, and the call goes on to bind it after the drop.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_drops_the_call_while_it_maps_the_input_withdraws_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_drop_before_dispatch(
        last_unique_id,
        deps,
        fixture,
        "timed-dropped-mapping",
        |entry| matches!(session_record(entry), Some(StreamSessionRecord::Mapping(_))),
    )
    .await
}

/// The input is bound.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_drops_the_call_before_its_dispatch_withdraws_the_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_drop_before_dispatch(
        last_unique_id,
        deps,
        fixture,
        "timed-dropped-undispatched",
        |entry| {
            matches!(
                session_record(entry),
                Some(StreamSessionRecord::CallerAttempt(_))
            )
        },
    )
    .await
}

/// The sender is updated after it dropped the call.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_is_updated_after_it_dropped_the_call_replays_its_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-updated",
        TestExecutorOverrides::default(),
    )
    .await?;
    let drop_call = call.sender_gate().await?;
    let after = call.sender_gate().await?;
    let loads = call.loads();
    let sent = call
        .send_and_drop(false, &IdempotencyKey::fresh(), &drop_call, &after)
        .await?;
    let before = call.executor.committed_oplog(&call.sender).await?;

    call.update_sender(fixture).await?;
    call.open(&after).await?;

    call.result_after_reload::<()>(sent, loads).await?;
    call.check_dropped_input_kept(&before, &ITEMS[..2]).await
}

/// A revert keeps the items up to the drop of the call, and removes the withdrawal of the input
/// that the drop recorded. The replayed drop withdraws the input again.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_is_reverted_to_its_drop_withdraws_the_input_again(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-reverted-drop",
        TestExecutorOverrides::default(),
    )
    .await?;
    let drop_call = call.sender_gate().await?;
    let after = call.sender_gate().await?;
    let loads = call.loads();
    let key = IdempotencyKey::fresh();
    let dropped = call.send_and_drop(false, &key, &drop_call, &after).await?;
    let withdrawal = call
        .executor
        .committed_oplog(&call.sender)
        .await?
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::StreamTerminal(_)))
        .expect("the drop ends the input")
        .oplog_index;
    dropped.abort();

    let cut = withdrawal.previous();
    call.revert_sender_to(cut).await?;
    call.open(&after).await?;
    let sent = call.spawn_send_and_drop(false, &key, &drop_call, &after);

    call.result_after_reload::<()>(sent, loads).await?;
    assert_eq!(
        SentInput::read(&call.oplog_without_reverted(cut).await?)?,
        SentInput {
            items: vec![(0, SchemaValue::U32(31)), (1, SchemaValue::U32(7))],
            terminals: vec![(
                2,
                StreamTerminal::Failed(StreamError::Interrupted("unbound RPC input".into()))
            )],
        }
    );
    Ok(())
}

/// The reader returned while its input was open. The fork has the recorded result of the call and
/// no attachment of the reader to the input.
#[test]
#[timeout("3 minutes")]
async fn a_fork_before_the_result_is_delivered_replays_the_open_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let worker_service = EmulatedWorkerService::start(WorkerServiceOptions::default()).await?;
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-forked",
        TestExecutorOverrides::default().with_worker_service(&worker_service),
    )
    .await?;
    let _sent = call.send_beyond_result(None).await?;
    let source = call.executor.committed_oplog(&call.sender).await?;
    let awaited = starts_of(&source, AWAITED_CALL)[0];

    let fork = call
        .executor
        .fork_worker(&call.sender, end_of(&source, awaited))
        .await?;

    let forked = call
        .executor
        .wait_for_committed_oplog(
            &fork,
            RESULT_TIMEOUT,
            "the fork to receive the result",
            received_result,
        )
        .await?;
    assert_eq!(
        SentInput::read(&forked)?,
        SentInput {
            items: vec![(0, SchemaValue::U32(31)), (1, SchemaValue::U32(7))],
            terminals: Vec::new(),
        }
    );
    let reader_oplog = call
        .executor
        .get_oplog(&call.reader, OplogIndex::INITIAL)
        .await?;
    assert_eq!(started(&reader_oplog, "read_two_items").len(), 1);
    Ok(())
}

/// The revert keeps the recorded result of the call, and removes its delivery to the guest.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_is_reverted_before_the_result_is_delivered_replays_its_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-reverted",
        TestExecutorOverrides::default(),
    )
    .await?;
    let key = IdempotencyKey::fresh();
    let cut = call.end_of_completed_send(&key).await?;
    let loads = call.loads();

    call.revert_sender_to(cut).await?;

    let sent = call.send_with_key(&key);
    assert_eq!(
        call.result_after_reload::<Vec<u32>>(sent, loads).await?,
        ITEMS
    );
    call.check_read_once(&call.oplog_without_reverted(cut).await?)
        .await
}

/// The reader returned while its input was open, and is deleted before the sender crashes. The
/// replay of the completed call takes the recorded items without the reader.
#[test]
#[timeout("3 minutes")]
async fn a_sender_whose_reader_is_deleted_replays_its_open_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-deleted-reader",
        TestExecutorOverrides::default(),
    )
    .await?;
    let after = call.sender_gate().await?;
    let loads = call.loads();
    let sent = call.send_beyond_result(Some(after.clone())).await?;

    call.executor.delete_worker(&call.reader).await?;
    call.executor.simulated_crash(&call.sender).await?;
    call.open(&after).await?;

    assert_eq!(
        call.result_after_reload::<Vec<u32>>(sent, loads).await?,
        ITEMS[..2]
    );
    Ok(())
}

/// The sender crashes while an ephemeral reader holds the result.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_crashes_during_an_ephemeral_call_gets_the_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-ephemeral",
        TestExecutorOverrides::default(),
    )
    .await?;
    let loads = call.loads();
    let sent = call.send_to_ephemeral(None);
    call.sender_recorded(ITEMS.len()).await?;

    call.executor.simulated_crash(&call.sender).await?;
    call.open(&call.reader_gate).await?;

    assert_eq!(
        call.result_after_reload::<Vec<u32>>(sent, loads).await?,
        ITEMS
    );
    call.check_items_recorded_once(ITEMS.map(SchemaValue::U32))
        .await
}

/// The sender crashes after an ephemeral reader returned.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_crashes_after_an_ephemeral_call_replays_its_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-ephemeral-completed",
        TestExecutorOverrides::default(),
    )
    .await?;
    let after = call.sender_gate().await?;
    let loads = call.loads();
    let sent = call.send_to_ephemeral(Some(after.clone()));
    call.open(&call.reader_gate).await?;
    call.executor
        .wait_for_committed_oplog(
            &call.sender,
            SETTLE_TIMEOUT,
            "the sender to wait after the result",
            |oplog| !starts_of(oplog, PROMISE_WAIT).is_empty(),
        )
        .await?;

    call.executor.simulated_crash(&call.sender).await?;
    call.open(&after).await?;

    assert_eq!(
        call.result_after_reload::<Vec<u32>>(sent, loads).await?,
        ITEMS
    );
    call.check_items_recorded_once(ITEMS.map(SchemaValue::U32))
        .await
}

/// The sender crashes after it dropped a call to an ephemeral reader.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_crashes_after_it_dropped_an_ephemeral_call_replays_its_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-ephemeral-dropped",
        TestExecutorOverrides::default(),
    )
    .await?;
    let drop_call = call.sender_gate().await?;
    let after = call.sender_gate().await?;
    let loads = call.loads();
    let sent = call
        .send_and_drop(true, &IdempotencyKey::fresh(), &drop_call, &after)
        .await?;
    let before = call.executor.committed_oplog(&call.sender).await?;

    call.executor.simulated_crash(&call.sender).await?;
    call.open(&after).await?;

    call.result_after_reload::<()>(sent, loads).await?;
    call.check_dropped_input_kept(&before, &ITEMS[..2]).await
}

/// A `stream<u8>` has a drain of its own.
#[test]
#[timeout("3 minutes")]
async fn a_sender_of_bytes_that_crashes_gets_the_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-bytes",
        TestExecutorOverrides::default(),
    )
    .await?;
    let loads = call.loads();
    let sent = call.executor.spawn_invoke_and_await(
        &call.component,
        &call.sender_key,
        "send_bytes",
        data_value!(call.reader_gate.clone()),
    );
    call.sender_recorded(3).await?;

    call.executor.simulated_crash(&call.sender).await?;
    call.open(&call.reader_gate).await?;

    assert_eq!(
        call.result_after_reload::<Vec<u8>>(sent, loads).await?,
        vec![31, 7, 202]
    );
    call.check_items_recorded_once([31, 7, 202].map(SchemaValue::U8))
        .await
}

/// The call forwards a stream of another reader, beside the timed one.
#[test]
#[timeout("3 minutes")]
async fn a_sender_of_a_forwarded_and_a_timed_input_that_crashes_gets_the_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-forwarded",
        TestExecutorOverrides::default(),
    )
    .await?;
    let loads = call.loads();
    let sent = call.executor.spawn_invoke_and_await(
        &call.component,
        &call.sender_key,
        "send_forwarded_and_timed",
        data_value!(call.reader_gate.clone()),
    );
    call.sender_recorded(ITEMS.len()).await?;

    call.executor.simulated_crash(&call.sender).await?;
    call.open(&call.reader_gate).await?;

    assert_eq!(
        call.result_after_reload::<Vec<Vec<u32>>>(sent, loads)
            .await?,
        vec![vec![401, 23], ITEMS.to_vec()]
    );
    call.check_items_recorded_once(ITEMS.map(SchemaValue::U32))
        .await
}

/// The sender crashes after it registered its input and before the call maps it, so its history
/// has no item.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_crashes_before_the_call_maps_its_input_sends_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-unmapped",
        TestExecutorOverrides::default(),
    )
    .await?;
    let mut registered = call
        .executor
        .gate_after_next_append(&call.sender.agent_id, |entry| {
            matches!(entry, OplogEntry::StreamRegistered { .. })
        })
        .await;
    let loads = call.loads();
    let sent = call.send(None, None);

    within(GATE_TIMEOUT, "the registered input", registered.entered()).await?;
    crash_while_held(&call, registered).await?;
    call.open(&call.reader_gate).await?;

    assert_eq!(
        call.result_after_reload::<Vec<u32>>(sent, loads).await?,
        ITEMS
    );
    call.check_input_crossed_once().await
}

/// The sender crashes while the reader holds a reservation for the call and has not attached to
/// its input yet.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_crashes_before_it_dispatches_the_call_sends_its_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let reservations = Arc::new(HeldReservationReply::default());
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-undispatched",
        TestExecutorOverrides {
            wrap_rpc: Some(reservations.clone().wrap_rpc()),
            ..Default::default()
        },
    )
    .await?;
    let loads = call.loads();
    let sent = call.send(None, None);
    within(
        GATE_TIMEOUT,
        "the reader to reserve the call",
        reservations.held.notified(),
    )
    .await?;

    call.executor.simulated_crash(&call.sender).await?;
    call.open(&call.reader_gate).await?;

    assert_eq!(
        call.result_after_reload::<Vec<u32>>(sent, loads).await?,
        ITEMS
    );
    call.check_input_crossed_once().await
}

/// The sender crashes after the call mapped its input and before the reader attaches to it.
#[test]
#[timeout("3 minutes")]
async fn a_sender_that_crashes_before_the_reader_attaches_sends_its_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let call = TimedCall::start(
        deps,
        last_unique_id,
        fixture,
        "timed-unattached",
        TestExecutorOverrides::default(),
    )
    .await?;
    let mut mapped = call
        .executor
        .gate_after_next_append(&call.sender.agent_id, |entry| {
            matches!(session_record(entry), Some(StreamSessionRecord::Mapping(_)))
        })
        .await;
    let loads = call.loads();
    let sent = call.send(None, None);

    within(GATE_TIMEOUT, "the mapped input", mapped.entered()).await?;
    crash_while_held(&call, mapped).await?;
    call.open(&call.reader_gate).await?;

    assert_eq!(
        call.result_after_reload::<Vec<u32>>(sent, loads).await?,
        ITEMS
    );
    call.check_input_crossed_once().await
}
