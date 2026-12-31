use super::*;
use crate::services::oplog::TEST_READ;
use crate::services::oplog::UnreadableOplog;
use crate::services::oplog::retention::OplogRetention;
use crate::services::oplog::{CommitLevel, OplogAddReceipt, OrderedOplogStart, PendingUpload};
use crate::services::worker_fork::ForkCallOwner;
use crate::services::worker_fork::publication::write_guest_result;
use async_trait::async_trait;
use golem_common::model::InterruptKind;
use golem_common::model::InvocationRequestOperation;
use golem_common::model::StoredAgentInvocationPayload;
use golem_common::model::card::{
    AgentCardHolder, Card, CardHolder, CardId, InvocationWalletPin, StoredCard, WalletVersionToken,
};
use golem_common::model::component::ComponentId;
use golem_common::model::durable_stream::StreamSessionRecord;
use golem_common::model::entity::EntityCallMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::oplog::payload::types::{
    SerializableHttpErrorCode, SerializableP3HttpBodyChunk, SerializableP3HttpConsumeBodyResult,
    SerializableToolRpcError,
};
use golem_common::model::oplog::{
    AgentError, DurableFunctionType, DurableInvocationId, FilesystemSnapshotName, HostRequest,
    HostRequestGolemToolInvocationRejected, HostRequestMonotonicClockDuration, HostRequestNoInput,
    HostResponse, HostResponseGolemApiFork, HostResponseMonotonicClockTimestamp,
    HostResponseP3HttpClientConsumeBodyChunk, HostResponseP3HttpClientConsumeBodyResult,
    HostStreamKind, OplogErrorKind, OplogPayload, PayloadId, RawOplogPayload,
};
use golem_common::model::oplog::{FinishedResult, ReturnedValue};
use golem_common::model::regions::OplogRegion;
use golem_common::model::{AgentId, ForkResult, Timestamp};
use golem_common::schema::IntoTypedSchemaValue;
use golem_common::schema::streaming::encode_recursive_stream_value;
use golem_service_base::error::worker_executor::OplogFailure;
use prost::Message;
use std::collections::BTreeMap;
use std::time::Duration;
use test_r::test;

mod marked_completions;
mod settlement_driver;

type StoredExternalPayload = (PayloadId, Vec<u8>, Vec<u8>);

/// Minimal in-memory `Oplog` used to drive a [`ReplayState`] over hand-built entries.
struct InMemoryOplog {
    retention: OplogRetention,
    entries: std::sync::Mutex<Vec<OplogEntry>>,
    /// Every index served by `read_exact`, in order.
    reads: std::sync::Mutex<Vec<OplogIndex>>,
    payload_downloads: AtomicUsize,
    fail_next_read_at: std::sync::Mutex<Option<OplogIndex>>,
    external_payloads: tokio::sync::Mutex<Vec<StoredExternalPayload>>,
    tasks: crate::worker::tasks::WorkerTasks,
}

impl InMemoryOplog {
    fn new() -> Self {
        Self {
            retention: OplogRetention::FULL,
            entries: std::sync::Mutex::new(Vec::new()),
            reads: std::sync::Mutex::new(Vec::new()),
            payload_downloads: AtomicUsize::new(0),
            fail_next_read_at: std::sync::Mutex::new(None),
            external_payloads: tokio::sync::Mutex::new(Vec::new()),
            tasks: Default::default(),
        }
    }
}

impl std::fmt::Debug for InMemoryOplog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryOplog")
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl Oplog for InMemoryOplog {
    fn retention(&self) -> OplogRetention {
        self.retention
    }

    async fn add_atomic_batch(
        &self,
        entries: Vec<OplogEntry>,
    ) -> Result<Vec<(OplogIndex, OplogEntry)>, crate::services::oplog::OplogError> {
        self.add_durable_stream_batch(Box::new(move |_| {
            entries
                .into_iter()
                .map(crate::services::oplog::DurableStreamOplogRecord::InlineEntry)
                .collect()
        }))
        .await
    }

    fn task_owner(&self) -> Option<&crate::worker::tasks::WorkerTasks> {
        Some(&self.tasks)
    }

    async fn add(
        &self,
        entry: OplogEntry,
    ) -> Result<OplogIndex, crate::services::oplog::OplogError> {
        let mut entries = self.entries.lock().unwrap();
        entries.push(entry);
        Ok(OplogIndex::from_u64(entries.len() as u64))
    }

    fn enqueue_add_with_assignment(
        &self,
        entry: OplogEntry,
        assigned: crate::services::oplog::OplogAssignment,
    ) -> OplogAddReceipt {
        let mut entries = self.entries.lock().unwrap();
        entries.push(entry);
        let index = OplogIndex::from_u64(entries.len() as u64);
        if let Some(assigned) = assigned {
            let _ = assigned.send(index);
        }
        Box::pin(async move { Ok(index) })
    }

    fn enqueue_add_pair(
        &self,
        start: OplogEntry,
        make_second: Box<dyn FnOnce(OplogIndex) -> OplogEntry + Send>,
    ) -> crate::services::oplog::OplogAddPairReceipt {
        let mut entries = self.entries.lock().unwrap();
        entries.push(start);
        let first_idx = OplogIndex::from_u64(entries.len() as u64);
        entries.push(make_second(first_idx));
        let second_idx = OplogIndex::from_u64(entries.len() as u64);
        Box::pin(async move { Ok((first_idx, second_idx)) })
    }

    async fn add_start_with_reserved_raw_payload(
        &self,
        serialized_request: Vec<u8>,
        build_start: Box<dyn FnOnce(RawOplogPayload) -> Result<OplogEntry, String> + Send>,
    ) -> Result<OrderedOplogStart, crate::services::oplog::OplogError> {
        let entry = build_start(RawOplogPayload::SerializedInline(serialized_request))?;
        let index = self.add(entry.clone()).await?;
        Ok(OrderedOplogStart {
            index,
            entry,
            pending_upload: PendingUpload::already_durable(),
        })
    }

    async fn add_start_with_indexed_reserved_raw_payload(
        &self,
        build_request: crate::services::oplog::IndexedReservedStartBuilder,
    ) -> Result<OrderedOplogStart, crate::services::oplog::OplogError> {
        let mut entries = self.entries.lock().unwrap();
        let index = OplogIndex::from_u64(entries.len() as u64 + 1);
        let (serialized_request, build_start) = build_request(index)?;
        let entry = build_start(RawOplogPayload::SerializedInline(serialized_request))?;
        entries.push(entry.clone());
        Ok(OrderedOplogStart {
            index,
            entry,
            pending_upload: PendingUpload::already_durable(),
        })
    }

    async fn drop_prefix(&self, _last_dropped_id: OplogIndex) -> u64 {
        0
    }

    async fn commit(
        &self,
        _level: CommitLevel,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, crate::services::oplog::OplogError> {
        Ok(BTreeMap::new())
    }

    async fn current_oplog_index(&self) -> OplogIndex {
        OplogIndex::from_u64(self.entries.lock().unwrap().len() as u64)
    }

    async fn last_added_non_hint_entry(&self) -> Option<OplogIndex> {
        None
    }

    async fn wait_for_replicas(
        &self,
        _replicas: u8,
        _timeout: Duration,
    ) -> Result<bool, crate::services::oplog::OplogError> {
        Ok(true)
    }

    async fn read_exact(
        &self,
        _permit: &crate::services::oplog::ReadPermit,
        oplog_index: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        let mut failure = self.fail_next_read_at.lock().unwrap();
        if *failure == Some(oplog_index) {
            *failure = None;
            return Err(UnreadableOplog::new(
                &test_agent_id().agent_id,
                crate::services::oplog::OplogReadError::source_failure(
                    crate::services::oplog::OplogReadSource::Other("test"),
                    "registration lookahead failed",
                ),
            ));
        }
        drop(failure);
        let entries = self.entries.lock().unwrap();
        let start: u64 = oplog_index.into();
        let mut result = BTreeMap::new();
        for i in start..(start + n) {
            let entry = entries.get((i - 1) as usize).unwrap_or_else(|| {
                panic!(
                    "Missing oplog entry in exact range [{oplog_index}..={}]",
                    OplogIndex::from_u64(start + n - 1)
                )
            });
            result.insert(OplogIndex::from_u64(i), entry.clone());
            self.reads.lock().unwrap().push(OplogIndex::from_u64(i));
        }
        Ok(result)
    }

    async fn length(&self) -> Result<u64, UnreadableOplog> {
        Ok(self.entries.lock().unwrap().len() as u64)
    }

    async fn upload_raw_payload(&self, data: Vec<u8>) -> Result<RawOplogPayload, String> {
        Ok(RawOplogPayload::SerializedInline(data))
    }

    async fn download_raw_payload(
        &self,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        self.payload_downloads.fetch_add(1, Ordering::Relaxed);
        self.external_payloads
            .lock()
            .await
            .iter()
            .find(|(id, hash, _)| id == &payload_id && hash == &md5_hash)
            .map(|(_, _, bytes)| bytes.clone())
            .ok_or_else(|| format!("missing test payload {payload_id}"))
    }
}

fn test_agent_id() -> OwnedAgentId {
    OwnedAgentId {
        environment_id: EnvironmentId::new(),
        agent_id: AgentId::from_parts(7, 1),
    }
}

async fn test_replay_state(
    owned_agent_id: OwnedAgentId,
    oplog: Arc<dyn Oplog>,
    skipped_regions: DeletedRegions,
    initial_snapshot_skip_end: Option<OplogIndex>,
) -> Result<ReplayState, WorkerExecutorError> {
    let horizon = oplog.current_oplog_index().await;
    ReplayState::new_for_owner(
        None,
        owned_agent_id,
        oplog,
        skipped_regions,
        initial_snapshot_skip_end,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        horizon,
        None,
        false,
        ReplayOverlap::SERIAL,
    )
    .await
}

fn stored_test_card(card_id: CardId) -> StoredCard {
    StoredCard::Concrete(Card {
        card_id,
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    })
}

fn replayed_invocation_id() -> golem_common::model::InvocationId {
    uuid::Uuid::from_u128(1).into()
}

fn invocation_started(wallet_pin: InvocationWalletPin) -> OplogEntry {
    invocation_started_for(replayed_invocation_id(), wallet_pin)
}

fn invocation_started_for(
    invocation_id: golem_common::model::InvocationId,
    wallet_pin: InvocationWalletPin,
) -> OplogEntry {
    OplogEntry::AgentInvocationStarted {
        ancestors: Default::default(),
        timestamp: Timestamp::now_utc(),
        invocation_id,
        operation: Box::new(InvocationRequestOperation::SaveSnapshot),
        payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::SaveSnapshot {
            caller: golem_common::model::caller::Caller::anonymous(),
        })),
        trace_id: TraceId::generate(),
        trace_states: Vec::new(),
        invocation_context: Vec::new(),
        wallet_pin: Box::new(wallet_pin),
    }
}

fn start_now() -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: HostFunctionName::MonotonicClockNow,
        invocation_id: None,
        observational_owner: None,
        request: Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
            HostRequestNoInput {},
        )))),
        durable_function_type: DurableFunctionType::ReadLocal,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    }
}

fn start_resolution() -> OplogEntry {
    start_named(HostFunctionName::MonotonicClockResolution)
}

/// A `ReadLocal` `Start` of `name` with a no-input request; the recorded kind is what matters
/// to the tests using it, not the durable function type the real host call would record.
pub fn start_named(name: HostFunctionName) -> OplogEntry {
    let mut entry = start_now();
    let OplogEntry::Start { function_name, .. } = &mut entry else {
        unreachable!();
    };
    *function_name = name;
    entry
}

fn rejected_tool_reconstruction_start(parent_start_index: OplogIndex) -> OplogEntry {
    let request =
        HostRequest::GolemToolInvocationRejected(HostRequestGolemToolInvocationRejected {
            attempt_ordinal: 0,
            tool_name: "reconstruction-test".to_string(),
            command_path: vec!["run".to_string()],
            input: None,
            input_decode_failure: None,
            has_stdin: false,
            has_stdout: false,
            has_stderr: false,
            call_mode: EntityCallMode::Synchronous,
            error: SerializableToolRpcError::Denied("recorded rejection".to_string()),
        });
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: Some(parent_start_index),
        function_name: HostFunctionName::GolemToolInvocationRejected,
        invocation_id: None,
        observational_owner: None,
        request: Some(OplogPayload::Inline(Box::new(request))),
        durable_function_type: DurableFunctionType::WriteLocal,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    }
}

async fn claim_rejected_tool_reconstruction(
    replay: &ReplayState,
    parent_start_index: OplogIndex,
) -> ReplayCallHandle {
    match replay
        .claim_start_or_replay_end(StartClaim::tool_invocation(
            &HostFunctionName::GolemEntityInvoke,
            &HostFunctionName::GolemToolInvocationRejected,
            &DurableFunctionType::WriteLocal,
            parent_start_index,
        ))
        .await
        .unwrap()
    {
        ReplayStartClaimOutcome::Claimed { handle, .. } => handle,
        ReplayStartClaimOutcome::ReplayEnded
        | ReplayStartClaimOutcome::DeletedRegion { .. }
        | ReplayStartClaimOutcome::StoreAlreadyLive => {
            panic!("expected rejected tool reconstruction Start")
        }
    }
}

/// Strict custom-root claim on behalf of a replaying Store, through the production
/// [`ReplayState::claim_custom_start_for_store`]: the tests here never expect a replay-end or
/// live-Store continuation, so those outcomes are failures.
async fn claim_custom_start(
    rs: &ReplayState,
    expected_function_name: &HostFunctionName,
    expected_function_type: &DurableFunctionType,
    expected_parent_start_index: Option<OplogIndex>,
    expected_invocation_id: DurableInvocationId,
) -> Result<ClaimedConcurrentStart, WorkerExecutorError> {
    match rs
        .claim_custom_start_for_store(
            expected_function_name,
            expected_function_type,
            expected_parent_start_index,
            expected_invocation_id,
            false,
        )
        .await?
    {
        CustomStartClaimOutcome::Claimed(claimed) => Ok(claimed),
        CustomStartClaimOutcome::ReplayEnded => {
            panic!("strict custom claim {expected_invocation_id} reached the replay end")
        }
        CustomStartClaimOutcome::StoreAlreadyLive => {
            panic!("strict custom claim {expected_invocation_id} was issued for a live Store")
        }
    }
}

fn custom_request(value: i32) -> HostRequest {
    HostRequest::Custom(value.into_typed_schema_value().unwrap())
}

/// An invocation id anchored at the `AgentInvocationStarted` the fixtures record at index 2,
/// which [`enter_invocation`] consumes.
fn test_invocation_id(ordinal: u64) -> DurableInvocationId {
    DurableInvocationId::new(OplogIndex::from_u64(2), ordinal)
}

/// Consumes the `AgentInvocationStarted` at the head of `rs`.
async fn enter_invocation(rs: &ReplayState) {
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("an invocation starts");
}

fn divergence_of(error: &WorkerExecutorError) -> &ReplayDivergence {
    match error {
        WorkerExecutorError::UnexpectedOplogEntry { divergence } => divergence,
        other => panic!("expected a replay divergence, got {other:?}"),
    }
}

fn host_call_of(step: &ReplayStep) -> &ReplayHostCall {
    match step {
        ReplayStep::HostCall(call) => call,
        other => panic!("expected a host call, got {other}"),
    }
}

/// Asserts that `error` is the divergence of the claim of `claimed` from the recorded `Start` of
/// `recorded` at `index`, on exactly the `mismatched` identity fields.
fn assert_start_divergence(
    error: &WorkerExecutorError,
    index: u64,
    recorded: HostFunctionName,
    claimed: HostFunctionName,
    mismatched: &[StartIdentityField],
) {
    let divergence = divergence_of(error);
    assert_eq!(
        divergence.oplog_index,
        OplogIndex::from_u64(index),
        "{error}"
    );
    assert_eq!(
        host_call_of(&divergence.expected).function_name,
        recorded.to_string()
    );
    assert_eq!(
        host_call_of(&divergence.actual).function_name,
        claimed.to_string()
    );
    assert_eq!(divergence.mismatched, mismatched, "{error}");
}

/// Asserts that `error` is the divergence of the claim of `claimed` from the recorded entry of
/// kind `recorded` at `index`, which is not a `Start`.
fn assert_entry_divergence(
    error: &WorkerExecutorError,
    index: u64,
    recorded: &str,
    claimed: HostFunctionName,
) {
    let divergence = divergence_of(error);
    assert_eq!(
        divergence.oplog_index,
        OplogIndex::from_u64(index),
        "{error}"
    );
    assert_eq!(divergence.expected, ReplayStep::described(recorded));
    assert_eq!(
        host_call_of(&divergence.actual).function_name,
        claimed.to_string()
    );
    assert!(divergence.mismatched.is_empty(), "{error}");
}

fn custom_start(name: &str, value: i32, parent: Option<u64>, invocation_id: u64) -> OplogEntry {
    custom_start_with_request(name, custom_request(value), parent, invocation_id)
}

fn custom_start_with_request(
    name: &str,
    request: HostRequest,
    parent: Option<u64>,
    invocation_id: u64,
) -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: parent.map(OplogIndex::from_u64),
        function_name: HostFunctionName::Custom(name.to_string()),
        invocation_id: Some(test_invocation_id(invocation_id)),
        observational_owner: None,
        request: Some(OplogPayload::Inline(Box::new(request))),
        durable_function_type: DurableFunctionType::ReadRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    }
}

fn custom_start_without_invocation_id(
    name: &str,
    request: HostRequest,
    parent: Option<u64>,
) -> OplogEntry {
    let mut entry = custom_start_with_request(name, request, parent, 0);
    let OplogEntry::Start { invocation_id, .. } = &mut entry else {
        unreachable!();
    };
    *invocation_id = None;
    entry
}

fn custom_end(start_index: u64, value: i32) -> OplogEntry {
    OplogEntry::End {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(start_index),
        response: Some(OplogPayload::Inline(Box::new(HostResponse::Custom(
            value.into_typed_schema_value().unwrap(),
        )))),
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
        tool_contract: None,
    }
}

fn observational_start_now(owner: u64, parent: Option<u64>) -> OplogEntry {
    let mut entry = start_now();
    let OplogEntry::Start {
        observational_owner,
        parent_start_index,
        ..
    } = &mut entry
    else {
        unreachable!();
    };
    *observational_owner = Some(OplogIndex::from_u64(owner));
    *parent_start_index = parent.map(OplogIndex::from_u64);
    entry
}

fn owned_start_now(parent: u64) -> OplogEntry {
    let mut entry = start_now();
    let OplogEntry::Start {
        parent_start_index, ..
    } = &mut entry
    else {
        unreachable!();
    };
    *parent_start_index = Some(OplogIndex::from_u64(parent));
    entry
}

fn stream_frame(parent: u64) -> OplogEntry {
    OplogEntry::HostStreamFrame {
        timestamp: Timestamp::now_utc(),
        parent_start_index: OplogIndex::from_u64(parent),
        kind: HostStreamKind::P3HttpRequestBody,
        payload: OplogPayload::Inline(Box::new(HostRequest::NoInput(HostRequestNoInput {}))),
    }
}

#[test]
async fn completed_custom_invocation_drains_nested_custom_subtree() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("outer", 1, None, 1),
        custom_start("inner", 2, Some(3), 2),
        custom_end(4, 20),
        custom_end(3, 10),
    ])
    .await;
    enter_invocation(&rs).await;

    let claimed = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("outer".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await
    .unwrap();
    match rs.await_resolution_outcome(claimed.handle).await.unwrap() {
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. }) => {
            assert_eq!(end_idx, OplogIndex::from_u64(6));
        }
        other => panic!("expected completed custom subtree, got {other:?}"),
    }
    assert!(rs.at_replay_tail());
}

#[test]
async fn incomplete_custom_invocation_drains_completed_descendants_then_reexecutes_root() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("outer", 1, None, 1),
        custom_start("inner", 2, Some(3), 2),
        custom_end(4, 20),
    ])
    .await;
    enter_invocation(&rs).await;

    let claimed = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("outer".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await
    .unwrap();
    assert_eq!(claimed.handle.start_idx(), OplogIndex::from_u64(3));
    assert!(matches!(
        rs.await_resolution_outcome(claimed.handle).await.unwrap(),
        ResolutionOutcome::Incomplete
    ));
}

#[test]
async fn ordinary_claim_never_claims_observational_start() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("outer", 1, None, 1),
        observational_start_now(3, None),
        start_now(),
    ])
    .await;
    enter_invocation(&rs).await;

    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    assert_eq!(handle.start_idx(), OplogIndex::from_u64(5));
}

#[test]
async fn custom_replay_skips_interleaved_observational_tree_without_stealing_sibling() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("outer", 1, None, 1),
        observational_start_now(3, None),
        anchored_start(2, 2),
        end_for(5, 42),
        end_for(4, 99),
        custom_end(3, 10),
    ])
    .await;
    enter_invocation(&rs).await;

    let custom = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("outer".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await
    .unwrap();
    let sibling = claim_anchored(&rs, 2, 2).await;
    assert_eq!(sibling.start_idx(), OplogIndex::from_u64(5));

    assert!(matches!(
        rs.await_resolution_outcome(sibling).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(6)
    ));
    assert!(matches!(
        rs.await_resolution_outcome(custom.handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(8)
    ));
}

#[test]
async fn custom_replay_skips_nested_observational_calls_and_stream_frames_by_identity() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("outer", 1, None, 1),
        observational_start_now(3, None),
        owned_start_now(4),
        stream_frame(5),
        end_for(5, 42),
        end_for(4, 99),
        custom_end(3, 10),
    ])
    .await;
    enter_invocation(&rs).await;

    let custom = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("outer".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await
    .unwrap();

    assert!(matches!(
        rs.await_resolution_outcome(custom.handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(9)
    ));
    assert!(rs.at_replay_tail());
}

#[test]
async fn outer_custom_replay_skips_observational_calls_owned_by_nested_custom_invocation() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("outer", 1, None, 1),
        custom_start("nested", 2, Some(3), 2),
        observational_start_now(4, None),
        end_for(5, 42),
        custom_end(4, 20),
        custom_end(3, 10),
    ])
    .await;
    enter_invocation(&rs).await;

    let outer = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("outer".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await
    .unwrap();

    assert!(matches!(
        rs.await_resolution_outcome(outer.handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(8)
    ));
    assert!(rs.at_replay_tail());
}

#[test]
async fn incomplete_observational_tree_does_not_block_custom_live_fallback() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("outer", 1, None, 1),
        observational_start_now(3, None),
    ])
    .await;
    enter_invocation(&rs).await;

    let custom = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("outer".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await
    .unwrap();

    assert!(matches!(
        rs.await_resolution_outcome(custom.handle).await.unwrap(),
        ResolutionOutcome::Incomplete
    ));
    assert!(rs.at_replay_tail());
}

#[test]
async fn delivered_observational_completion_does_not_block_custom_live_fallback() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("outer", 1, None, 1),
        observational_start_now(3, None),
        end_for(4, 42),
        delivered_for(4),
        observational_start_now(3, None),
    ])
    .await;
    enter_invocation(&rs).await;

    let custom = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("outer".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await
    .unwrap();

    assert!(matches!(
        rs.await_resolution_outcome(custom.handle).await.unwrap(),
        ResolutionOutcome::Incomplete
    ));
    assert!(rs.at_replay_tail());
}

#[test]
async fn observational_call_finishing_after_custom_terminal_is_still_skipped() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("outer", 1, None, 1),
        custom_end(3, 10),
        observational_start_now(3, None),
        end_for(5, 99),
        remove_retry_policy(),
    ])
    .await;
    enter_invocation(&rs).await;

    let custom = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("outer".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await
    .unwrap();
    assert!(matches!(
        rs.await_resolution_outcome(custom.handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(4)
    ));

    let next = rs
        .try_get_oplog_entry(|entry| matches!(entry, OplogEntry::RemoveRetryPolicy { .. }))
        .await
        .unwrap();
    assert_eq!(next.map(|(idx, _)| idx), Some(OplogIndex::from_u64(7)));
}

#[test]
async fn custom_replay_skips_observational_cancellation() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("outer", 1, None, 1),
        observational_start_now(3, None),
        cancelled_for(4),
        custom_end(3, 10),
    ])
    .await;
    enter_invocation(&rs).await;

    let custom = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("outer".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await
    .unwrap();

    assert!(matches!(
        rs.await_resolution_outcome(custom.handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(6)
    ));
    assert!(rs.at_replay_tail());
}

#[test]
async fn custom_claim_matches_identical_generators_by_invocation_id_in_reverse_order() {
    let no_input: HostRequest = HostRequestNoInput {}.into();
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start_with_request("generator", no_input.clone(), None, 1),
        custom_start_with_request("generator", no_input.clone(), None, 2),
        custom_end(3, 10),
        custom_end(4, 20),
    ])
    .await;
    enter_invocation(&rs).await;
    let name = HostFunctionName::Custom("generator".to_string());
    let second = claim_custom_start(
        &rs,
        &name,
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(2),
    )
    .await
    .unwrap();
    let first = claim_custom_start(
        &rs,
        &name,
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await
    .unwrap();
    assert_eq!(first.handle.start_idx(), OplogIndex::from_u64(3));
    assert_eq!(second.handle.start_idx(), OplogIndex::from_u64(4));
    assert!(matches!(
        rs.await_resolution_outcome(first.handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(5)
    ));
    assert!(matches!(
        rs.await_resolution_outcome(second.handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(6)
    ));
}

#[test]
async fn custom_claim_rejects_start_without_invocation_id() {
    let no_input: HostRequest = HostRequestNoInput {}.into();
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start_without_invocation_id("generator", no_input.clone(), None),
        custom_end(3, 10),
    ])
    .await;
    enter_invocation(&rs).await;

    let result = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("generator".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await;
    let Err(err) = result else {
        panic!("custom replay must require a deterministic invocation ID");
    };
    let generator = HostFunctionName::Custom("generator".to_string());
    assert_start_divergence(
        &err,
        3,
        generator.clone(),
        generator,
        &[StartIdentityField::InvocationId],
    );
}

#[test]
async fn custom_claim_never_claims_observational_start_with_same_invocation_id() {
    let request = custom_request(1);
    let mut observational = custom_start_with_request("operation", request.clone(), None, 2);
    let OplogEntry::Start {
        observational_owner,
        ..
    } = &mut observational
    else {
        unreachable!();
    };
    *observational_owner = Some(OplogIndex::from_u64(3));

    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("owner", 0, None, 1),
        observational,
        custom_start_with_request("operation", request.clone(), None, 2),
    ])
    .await;
    enter_invocation(&rs).await;

    let claimed = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("operation".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(2),
    )
    .await
    .unwrap();

    assert_eq!(claimed.handle.start_idx(), OplogIndex::from_u64(5));
}

#[test]
async fn custom_claim_ignores_start_without_invocation_id_before_exact_match() {
    let request = custom_request(1);
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start_without_invocation_id("operation", request.clone(), None),
        custom_start_with_request("operation", request.clone(), None, 2),
        custom_end(3, 10),
        custom_end(4, 20),
    ])
    .await;
    enter_invocation(&rs).await;

    let claimed = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("operation".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(2),
    )
    .await
    .unwrap();
    assert_eq!(claimed.handle.start_idx(), OplogIndex::from_u64(4));
}

#[test]
async fn custom_claim_rejects_wrong_metadata_for_exact_id() {
    let request = custom_request(1);
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start_with_request("different-operation", request.clone(), None, 2),
    ])
    .await;
    enter_invocation(&rs).await;

    let result = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("operation".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(2),
    )
    .await;
    let Err(err) = result else {
        panic!("an exact invocation ID with divergent metadata must be rejected");
    };
    assert_start_divergence(
        &err,
        3,
        HostFunctionName::Custom("different-operation".to_string()),
        HostFunctionName::Custom("operation".to_string()),
        &[StartIdentityField::FunctionName],
    );
}

#[test]
async fn custom_claim_id_can_be_reused_after_replay_restart() {
    let entries = vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        custom_start("operation", 1, None, 1),
        custom_end(3, 10),
    ];
    let rs = replay_state_over(entries.clone()).await;
    enter_invocation(&rs).await;
    let name = HostFunctionName::Custom("operation".to_string());
    let invocation_id = test_invocation_id(1);

    let claimed = claim_custom_start(
        &rs,
        &name,
        &DurableFunctionType::ReadRemote,
        None,
        invocation_id,
    )
    .await
    .unwrap();
    assert!(matches!(
        rs.await_resolution_outcome(claimed.handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));

    drop(rs);
    let rs = replay_state_over(entries).await;
    enter_invocation(&rs).await;
    let claimed_again = claim_custom_start(
        &rs,
        &name,
        &DurableFunctionType::ReadRemote,
        None,
        invocation_id,
    )
    .await
    .unwrap();
    assert_eq!(claimed_again.handle.start_idx(), OplogIndex::from_u64(3));
}

fn remove_retry_policy() -> OplogEntry {
    OplogEntry::RemoveRetryPolicy {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: None,
        name: "replay-policy".to_string(),
        invocation_id: None,
    }
}

fn anchored_remove_retry_policy(parent_start_index: u64) -> OplogEntry {
    OplogEntry::RemoveRetryPolicy {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: Some(OplogIndex::from_u64(parent_start_index)),
        name: "replay-policy".to_string(),
        invocation_id: None,
    }
}

fn anchored_error(entity_parent_start_index: u64, retry_from: u64) -> OplogEntry {
    OplogEntry::error(
        Some(OplogIndex::from_u64(entity_parent_start_index)),
        OplogErrorKind::Invocation,
        Some(replayed_invocation_id()),
        AgentError::TransientError("retry".to_string()),
        OplogIndex::from_u64(retry_from),
        None,
        None,
        None,
    )
}

fn persisted_entry(entry: &OplogEntry) -> OplogEntry {
    use golem_common::serialization::{deserialize, serialize};
    deserialize(&serialize(entry).unwrap()).unwrap()
}

fn inline_response(payload: OplogPayload<HostResponse>) -> HostResponse {
    match payload {
        OplogPayload::Inline(response) => *response,
        OplogPayload::SerializedInline { bytes, .. } => {
            golem_common::serialization::deserialize(&bytes).unwrap()
        }
        OplogPayload::External { .. } => panic!("expected an inline response"),
    }
}

pub fn end_for(start_index: u64, nanos: u64) -> OplogEntry {
    OplogEntry::End {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(start_index),
        response: Some(OplogPayload::Inline(Box::new(
            HostResponse::MonotonicClockTimestamp(HostResponseMonotonicClockTimestamp { nanos }),
        ))),
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
        tool_contract: None,
    }
}

/// A `Start` for the sequential `golem::api` fork pair.
fn fork_start() -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: HostFunctionName::GolemApiFork,
        invocation_id: None,
        observational_owner: None,
        request: Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
            HostRequestNoInput {},
        )))),
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    }
}

pub async fn replay_state_over(entries: Vec<OplogEntry>) -> ReplayState {
    replay_state_and_oplog_over(entries).await.0
}

async fn disposal_replay_state_over(entries: Vec<OplogEntry>) -> (ReplayState, Arc<InMemoryOplog>) {
    let indexed = entries
        .iter()
        .cloned()
        .enumerate()
        .map(|(offset, entry)| (OplogIndex::from_u64(offset as u64 + 1), entry))
        .collect();
    let status = golem_common::model::AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(entries.len() as u64),
        entity_replay_progress: crate::worker::status::calculate_entity_replay_progress(
            Default::default(),
            &DeletedRegions::default(),
            &DeletedRegions::default(),
            &indexed,
        )
        .unwrap(),
        ..Default::default()
    };
    let (replay, oplog) = replay_state_and_oplog_over(entries).await;
    replay
        .install_entity_replay_progress(&status, status.oplog_idx)
        .await
        .unwrap();
    (replay, oplog)
}

#[test]
#[test_r::timeout("30s")]
async fn entity_replay_routes_retire_only_the_completed_entity_members() {
    let mut entries = vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_named(HostFunctionName::GolemEntityInvoke),
    ];
    for _ in 0..64 {
        let start = entries.len() as u64 + 1;
        entries.push(start_with_parent(2));
        entries.push(end_for(start, 41));
    }
    let sibling = OplogIndex::from_u64(entries.len() as u64 + 1);
    entries.push(start_named(HostFunctionName::GolemEntityInvoke));
    entries.push(end_for(sibling.as_u64(), 42));
    entries.push(end_for(2, 43));
    let target = OplogIndex::from_u64(entries.len() as u64);
    let rs = replay_state_over(entries).await;
    while rs.last_replayed_index() < target {
        let mut tx = rs.cursor.tx().await.unwrap();
        let (index, entry, _bytes) = tx.raw_read_next_oplog_entry().await.unwrap();
        if index == sibling.next() {
            assert_eq!(
                tx.st.entity_route_members[&sibling],
                HashSet::from([sibling])
            );
            assert_eq!(
                tx.st.entity_route_members[&OplogIndex::from_u64(2)].len(),
                65
            );
        }
        tx.commit_consumed_entry(index, &entry).await.unwrap();
        if index == sibling.next() {
            assert!(!tx.st.entity_route_members.contains_key(&sibling));
            assert!(!tx.st.entity_start_routes.contains_key(&sibling));
            assert_eq!(
                tx.st.entity_route_members[&OplogIndex::from_u64(2)].len(),
                65
            );
        }
        rs.cursor.finish_tx(tx);
    }
    let state = rs.cursor.state.lock().await;
    assert!(state.entity_start_routes.is_empty());
    assert!(state.entity_route_members.is_empty());
}

#[test]
#[test_r::timeout("30s")]
async fn disposal_refusal_uses_folded_boundary_without_oplog_reads() {
    use golem_common::model::oplog::attachment::{
        ToolAttachmentId, ToolAttachmentSlot, ToolAttachmentTerminal,
    };
    use golem_common::model::oplog::payload::types::SerializableToolAdmissionRefusal;
    let (rs, oplog) = disposal_replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_named(HostFunctionName::GolemEntityInvoke),
        start_with_parent(2),
        end_for(3, 42),
        start_with_parent(3),
        end_for(5, 41),
        end_for(2, 43),
    ])
    .await;
    let operation = crate::durable_host::tool::operation::tests::replay_operation(2);
    let refusal = SerializableToolAdmissionRefusal::BeforeAttachmentDisposal {
        attachment: ToolAttachmentId {
            creation_start: OplogIndex::from_u64(2),
            slot: ToolAttachmentSlot::Stdout,
        },
        terminal: ToolAttachmentTerminal::HostResourceExhausted,
    };
    operation.install_recorded_admission_refusal(refusal.clone(), OplogIndex::from_u64(7));
    let reads = oplog.reads.lock().unwrap().clone();
    for _ in 0..100 {
        assert_eq!(
            rs.disposal_admission_refusal(&operation).await.unwrap(),
            None
        );
    }
    assert_eq!(*oplog.reads.lock().unwrap(), reads);
    let root = rs
        .claim_concurrent_start(
            &HostFunctionName::GolemEntityInvoke,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.drain_awaited_terminals().await.unwrap();
    {
        let state = rs.cursor.state.lock().await;
        assert!(
            state.entity_start_routes.is_empty(),
            "closed entities retire routing history"
        );
        assert!(state.entity_route_members.is_empty());
        assert_eq!(
            state
                .starts
                .retained_summary()
                .entities
                .get(&OplogIndex::from_u64(2)),
            Some(&2)
        );
    }
    let parent = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    rs.await_resolution(parent).await.unwrap();
    assert_eq!(
        rs.cursor
            .state
            .lock()
            .await
            .starts
            .retained_summary()
            .entities
            .get(&OplogIndex::from_u64(2)),
        Some(&1)
    );
    let reads = oplog.reads.lock().unwrap().clone();
    for _ in 0..100 {
        assert_eq!(
            rs.disposal_admission_refusal(&operation).await.unwrap(),
            None,
            "retained grandchild remains a blocker after claiming its parent"
        );
    }
    assert_eq!(*oplog.reads.lock().unwrap(), reads);
    let child = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(3),
        )
        .await
        .unwrap();
    rs.await_resolution(child).await.unwrap();
    assert!(
        rs.cursor
            .state
            .lock()
            .await
            .starts
            .retained_summary()
            .entities
            .is_empty()
    );
    let reads = oplog.reads.lock().unwrap().clone();
    for _ in 0..100 {
        assert_eq!(
            rs.disposal_admission_refusal(&operation).await.unwrap(),
            Some(refusal.clone())
        );
    }
    assert_eq!(*oplog.reads.lock().unwrap(), reads);

    // An index installed for an older horizon must not authorize a newly exposed terminal.
    rs.cursor.state.lock().await.entity_replay_horizon = OplogIndex::from_u64(6);
    assert!(rs.disposal_admission_refusal(&operation).await.is_err());
    rs.cursor.state.lock().await.entity_replay_horizon = OplogIndex::from_u64(7);
    rs.set_replay_target(OplogIndex::from_u64(6)).await.unwrap();
    assert_eq!(
        rs.disposal_admission_refusal(&operation).await.unwrap(),
        None
    );
    rs.set_replay_target(OplogIndex::from_u64(7)).await.unwrap();
    rs.cursor.state.lock().await.skipped_regions =
        DeletedRegions::from_regions([OplogRegion::from_range(7..=7)]);
    let reads = oplog.reads.lock().unwrap().clone();
    assert!(rs.disposal_admission_refusal(&operation).await.is_err());
    rs.cursor.state.lock().await.skipped_regions = DeletedRegions::default();
    let mismatched = crate::durable_host::tool::operation::tests::replay_operation(2);
    mismatched.install_recorded_admission_refusal(refusal, OplogIndex::from_u64(6));
    assert!(rs.disposal_admission_refusal(&mismatched).await.is_err());
    rs.cursor
        .state
        .lock()
        .await
        .entity_replay_progress
        .completed
        .remove(&OplogIndex::from_u64(2));
    assert!(rs.disposal_admission_refusal(&operation).await.is_err());
    assert_eq!(*oplog.reads.lock().unwrap(), reads);
    rs.await_resolution(root).await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn disposal_refusal_retained_membership_ignores_observational_owner() {
    use golem_common::model::oplog::attachment::{
        ToolAttachmentId, ToolAttachmentSlot, ToolAttachmentTerminal,
    };
    use golem_common::model::oplog::payload::types::SerializableToolAdmissionRefusal;
    let mut unrelated = start_now();
    if let OplogEntry::Start {
        observational_owner,
        ..
    } = &mut unrelated
    {
        *observational_owner = Some(OplogIndex::from_u64(2));
    }
    let (rs, oplog) = disposal_replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_named(HostFunctionName::GolemEntityInvoke),
        unrelated,
        end_for(3, 41),
        end_for(2, 42),
    ])
    .await;
    let root = rs
        .claim_concurrent_start(
            &HostFunctionName::GolemEntityInvoke,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.drain_awaited_terminals().await.unwrap();
    assert!(rs.has_unclaimed_retained_starts());
    {
        let state = rs.cursor.state.lock().await;
        assert!(state.entity_start_routes.is_empty());
        assert!(state.starts.retained_summary().entities.is_empty());
        assert!(
            state
                .starts
                .retained_iter()
                .map(|(_, retained)| retained)
                .all(|retained| retained.enclosing_entities.is_empty())
        );
    }
    let operation = crate::durable_host::tool::operation::tests::replay_operation(2);
    let refusal = SerializableToolAdmissionRefusal::BeforeAttachmentDisposal {
        attachment: ToolAttachmentId {
            creation_start: OplogIndex::from_u64(2),
            slot: ToolAttachmentSlot::Stdout,
        },
        terminal: ToolAttachmentTerminal::HostResourceExhausted,
    };
    operation.install_recorded_admission_refusal(refusal.clone(), OplogIndex::from_u64(5));
    let reads = oplog.reads.lock().unwrap().clone();
    assert_eq!(
        rs.disposal_admission_refusal(&operation).await.unwrap(),
        Some(refusal)
    );
    assert_eq!(*oplog.reads.lock().unwrap(), reads);
    rs.await_resolution(root).await.unwrap();
}

#[test]
async fn refused_or_typed_loss_repair_keeps_a_completed_write_sibling() {
    for typed_loss in [false, true] {
        let owner_name = HostFunctionName::Custom("test:owner".to_string());
        let sibling_name = HostFunctionName::Custom("test:sibling-write".to_string());
        let write_start = |name| {
            let mut start = start_named(name);
            if let OplogEntry::Start {
                durable_function_type,
                ..
            } = &mut start
            {
                *durable_function_type = DurableFunctionType::WriteRemote;
            }
            start
        };
        let (replay, oplog) = replay_state_and_oplog_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            write_start(owner_name.clone()),
            write_start(sibling_name.clone()),
            end_for(3, 42),
        ])
        .await;
        let before = oplog.entries.lock().unwrap().clone();
        let owner = replay
            .claim_concurrent_start(&owner_name, &DurableFunctionType::WriteRemote)
            .await
            .unwrap();
        assert!(matches!(
            replay.await_resolution_outcome(owner).await.unwrap(),
            ResolutionOutcome::Incomplete
        ));
        let loss = HostResponse::P3HttpClientConsumeBodyResult(
            HostResponseP3HttpClientConsumeBodyResult {
                result: SerializableP3HttpConsumeBodyResult::HttpError(
                    SerializableHttpErrorCode::HttpResponseIncomplete,
                ),
            },
        );
        if typed_loss {
            let mut terminal = end_for(2, 0);
            let OplogEntry::End { response, .. } = &mut terminal else {
                unreachable!()
            };
            *response = Some(OplogPayload::Inline(Box::new(loss.clone())));
            oplog.add(terminal).await.unwrap();
        } else {
            replay.abandon_replay_for_failure().await.unwrap();
        }
        assert!(!replay.is_live_published());
        let sibling = replay
            .claim_concurrent_start(&sibling_name, &DurableFunctionType::WriteRemote)
            .await
            .unwrap();
        assert_eq!(sibling.start_idx(), OplogIndex::from_u64(3));
        assert!(
            matches!(replay.await_resolution(sibling).await.unwrap(), Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(4))
        );
        {
            let entries = oplog.entries.lock().unwrap();
            assert_eq!(&entries[..before.len()], before.as_slice());
            assert_eq!(entries.len(), before.len() + usize::from(typed_loss));
        }
        if typed_loss {
            let recovered = test_replay_state(
                test_agent_id(),
                oplog.clone(),
                DeletedRegions::default(),
                None,
            )
            .await
            .unwrap();
            let owner = recovered
                .claim_concurrent_start(&owner_name, &DurableFunctionType::WriteRemote)
                .await
                .unwrap();
            let Resolution::Completed {
                response: Some(response),
                ..
            } = recovered.await_resolution(owner).await.unwrap()
            else {
                panic!("typed loss must replay under the original Start");
            };
            assert_eq!(inline_response(response), loss);
            let sibling = recovered
                .claim_concurrent_start(&sibling_name, &DurableFunctionType::WriteRemote)
                .await
                .unwrap();
            assert!(
                matches!(recovered.await_resolution(sibling).await.unwrap(), Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(4))
            );
        }
    }
}

/// A replay state over `entries` for an agent whose invocations may overlap.
async fn overlapping_replay_state_over(entries: Vec<OplogEntry>) -> ReplayState {
    replay_state_with_overlap_over(
        entries,
        ReplayOverlap::new(InvocationOverlap::Overlapping, BTreeMap::new()),
    )
    .await
}

/// A replay state over `entries` for an agent whose invocations overlap as `overlap` says.
async fn replay_state_with_overlap_over(
    entries: Vec<OplogEntry>,
    overlap: ReplayOverlap,
) -> ReplayState {
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in entries {
        oplog.add(entry).await.unwrap();
    }
    let horizon = oplog.current_oplog_index().await;
    ReplayState::new_for_owner(
        None,
        test_agent_id(),
        oplog as Arc<dyn Oplog>,
        DeletedRegions::default(),
        None,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        horizon,
        None,
        false,
        overlap,
    )
    .await
    .expect("failed to build replay state")
}

pub async fn pending_spill_fixture(observational_child: Option<bool>) -> (ReplayState, StartClaim) {
    let oplog = Arc::new(InMemoryOplog::new());
    let mut entries = vec![OplogEntry::RecoverySucceeded {
        timestamp: Timestamp::now_utc(),
    }];
    let (target, claim) = if let Some(observational) = observational_child {
        entries.extend([
            unpinned_invocation_started(),
            custom_start("outer", 1, None, 1),
            start_resolution(),
            if observational {
                observational_start_now(3, None)
            } else {
                start_with_parent(3)
            },
            end_for(5, 41),
            log_entry(),
            remove_retry_policy(),
        ]);
        (
            6,
            StartClaim::custom_invocation(
                &HostFunctionName::Custom("outer".into()),
                &DurableFunctionType::ReadRemote,
                None,
                test_invocation_id(1),
            ),
        )
    } else {
        entries.extend([
            start_now(),
            remove_retry_policy(),
            end_for(2, 41),
            delivered_for(2),
        ]);
        (
            3,
            StartClaim::unowned(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            ),
        )
    };
    *oplog.entries.lock().unwrap() = entries;
    let replay = ReplayState::new_for_owner(
        Some(crate::services::agent_filesystem::ReplayScratch::temporary().await),
        test_agent_id(),
        oplog,
        DeletedRegions::default(),
        None,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        OplogIndex::from_u64(target),
        None,
        false,
        ReplayOverlap::SERIAL,
    )
    .await
    .unwrap();
    if observational_child.is_some() {
        enter_invocation(&replay).await;
    }
    (replay, claim)
}

async fn replay_state_and_oplog_over(
    entries: Vec<OplogEntry>,
) -> (ReplayState, Arc<InMemoryOplog>) {
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in entries {
        oplog.add(entry).await.unwrap();
    }
    let rs = test_replay_state(
        test_agent_id(),
        oplog.clone() as Arc<dyn Oplog>,
        DeletedRegions::default(),
        None,
    )
    .await
    .expect("failed to build replay state");
    (rs, oplog)
}

pub fn replay_linear_memory() -> crate::services::linear_memory::LinearMemoryTracker {
    let now = std::time::Instant::now();
    let memory = crate::services::linear_memory::LinearMemoryTracker::new(
        2,
        2,
        golem_common::model::agent::AgentMode::Durable,
        true,
        true,
        Arc::new(crate::services::resource_limits::AtomicResourceEntry::new(
            0, 10, 0, 0, 0,
        )),
        Arc::new(std::sync::Mutex::new(
            crate::services::active_agents::MemoryGrant::inert(2),
        )),
        now,
    );
    memory.grow(2, now);
    memory
}

async fn held_completed_reconstruction() -> (
    ReplayState,
    Arc<InMemoryOplog>,
    crate::durable_host::concurrent::HistoricalReconstruction,
) {
    let parent = OplogIndex::from_u64(2);
    let start = rejected_tool_reconstruction_start(parent);
    let oplog = Arc::new(InMemoryOplog::new());
    oplog
        .add(OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        })
        .await
        .unwrap();
    oplog.add(unpinned_invocation_started()).await.unwrap();
    oplog.add(start).await.unwrap();
    oplog.add(end_for(3, 1)).await.unwrap();
    let replay = test_replay_state(
        test_agent_id(),
        oplog.clone(),
        DeletedRegions::default(),
        None,
    )
    .await
    .expect("failed to build replay state");
    enter_invocation(&replay).await;
    replay.take_new_replay_events();
    let mut handle = claim_rejected_tool_reconstruction(&replay, parent).await;
    let mut reconstruction = handle
        .take_historical_reconstruction()
        .expect("reconstruction guard");
    assert!(matches!(
        replay.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));
    reconstruction.body_settled();
    (replay, oplog, reconstruction)
}

#[test]
#[test_r::timeout("30s")]
async fn initializer_enumeration_preserves_growth_before_native_publication() -> anyhow::Result<()>
{
    use crate::services::active_agents::MemoryGrant;
    use crate::services::linear_memory::LinearMemoryTracker;
    use crate::services::resource_limits::AtomicResourceEntry;
    use golem_common::model::agent::AgentMode;
    use std::sync::Mutex;
    use std::time::Instant;
    use wasmtime::{Engine, MemoryKind, Module, ResourceLimiterAsync, Store};

    struct Allocation {
        tracker: LinearMemoryTracker,
        oplog: Arc<InMemoryOplog>,
    }

    #[async_trait]
    #[golem_async_trait::region_simple]
    impl ResourceLimiterAsync for Allocation {
        async fn memory_growing(
            &mut self,
            current: usize,
            desired: usize,
            _maximum: Option<usize>,
            _kind: MemoryKind,
        ) -> wasmtime::Result<bool> {
            let growth = self
                .tracker
                .prepare_unshared_growth(current, desired)
                .unwrap();
            self.tracker
                .retain_growth_grant(MemoryGrant::inert(growth.admission_delta));
            Ok(true)
        }

        fn memory_grown(&mut self, current: usize, desired: usize, _kind: MemoryKind) {
            self.tracker
                .grow_and_record((desired - current) as u64, Instant::now(), |delta| {
                    self.oplog
                        .entries
                        .lock()
                        .unwrap()
                        .push(OplogEntry::grow_memory(delta));
                });
        }

        async fn table_growing(
            &mut self,
            _current: usize,
            _desired: usize,
            _maximum: Option<usize>,
        ) -> wasmtime::Result<bool> {
            Ok(true)
        }
    }

    const PAGE: u64 = 65536;
    let engine =
        Engine::new(&golem_common::wasmtime_config::create_wasmtime_config_without_fs_cache())?;
    let module = Module::new(
        &engine,
        r#"
        (module
          (import "test" "begin-native-publication" (func $begin))
          (memory (export "memory") 40 100)
          (func $init
            (call $begin)
            (if (i32.eq (memory.grow (i32.const 20)) (i32.const -1)) (then unreachable)))
          (func (export "grow-later")
            (if (i32.eq (memory.grow (i32.const 1)) (i32.const -1)) (then unreachable)))
          (start $init))
    "#,
    )?;
    for saved_pages in [20, 40, 80] {
        let (replay, oplog, reconstruction) = held_completed_reconstruction().await;
        drop(reconstruction);
        let entered = Arc::new(tokio::sync::Barrier::new(2));
        let release = Arc::new(tokio::sync::Barrier::new(2));
        *replay.cursor.primary_publication_gate.lock().unwrap() =
            Some((entered.clone(), release.clone()));
        let tracker = LinearMemoryTracker::new(
            saved_pages * PAGE,
            saved_pages * PAGE,
            AgentMode::Durable,
            true,
            false,
            Arc::new(AtomicResourceEntry::new(0, 100 * PAGE as usize, 0, 0, 0)),
            Arc::new(Mutex::new(MemoryGrant::inert(saved_pages * PAGE))),
            Instant::now(),
        );
        let mut store = Store::new(
            &engine,
            Allocation {
                tracker: tracker.clone(),
                oplog: oplog.clone(),
            },
        );
        store.limiter_async(|state| state);
        store.set_fuel(u64::MAX)?;
        store.set_epoch_deadline(u64::MAX);
        let task = Arc::new(Mutex::new(None));
        let mut linker = wasmtime::Linker::new(&engine);
        linker.func_wrap_async("test", "begin-native-publication", {
            let replay = replay.clone();
            let task = task.clone();
            move |caller: wasmtime::Caller<'_, Allocation>, (): ()| {
                let tracker = caller.data().tracker.clone();
                let oplog = caller.data().oplog.clone();
                let replay = replay.clone();
                let entered = entered.clone();
                let task = task.clone();
                Box::new(async move {
                    // Orchestrate the native transition; this is not a tool-host substitute.
                    *task.lock().unwrap() = Some(tokio::spawn(async move {
                        tracker.start_memory_accounting(false, |bytes| {
                            oplog
                                .entries
                                .lock()
                                .unwrap()
                                .push(OplogEntry::memory_size_reconciled(bytes));
                        });
                        replay.publish_primary_live(&tracker).await
                    }));
                    entered.wait().await;
                    Ok(())
                })
            }
        })?;
        let instance = linker.instantiate_async(&mut store, &module).await?;
        let memory = instance.get_memory(&mut store, "memory").unwrap();
        let actual = memory.data_size(&store) as u64;
        assert_eq!(actual, 60 * PAGE);
        assert!(!replay.is_live_published());
        let delta = tracker.reconcile(actual, Instant::now());
        assert_eq!(delta, 20 * PAGE);
        oplog
            .entries
            .lock()
            .unwrap()
            .push(OplogEntry::grow_memory(delta));
        assert_eq!(tracker.current_bytes(), actual);
        let history = || {
            oplog
                .entries
                .lock()
                .unwrap()
                .iter()
                .filter_map(|entry| match entry {
                    OplogEntry::MemorySizeReconciled { bytes, .. } => Some((true, *bytes)),
                    OplogEntry::GrowMemory { delta, .. } => Some((false, *delta)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut expected = Vec::new();
        if saved_pages != 40 {
            expected.push((true, 40 * PAGE));
        }
        expected.push((false, 20 * PAGE));
        assert_eq!(history(), expected);
        release.wait().await;
        let task = task.lock().unwrap().take().unwrap();
        task.await??;
        assert!(replay.is_live_published());
        instance
            .get_typed_func::<(), ()>(&mut store, "grow-later")?
            .call_async(&mut store, ())
            .await?;
        expected.push((false, PAGE));
        assert_eq!(history(), expected);
        let persisted = history()
            .iter()
            .fold(saved_pages * PAGE, |total, &(absolute, bytes)| {
                if absolute { bytes } else { total + bytes }
            });
        assert_eq!(persisted, memory.data_size(&store) as u64);
        assert_eq!(persisted, tracker.current_bytes());
        assert_eq!(persisted, tracker.reserved_bytes());
    }
    Ok(())
}

#[test]
async fn primary_publication_requires_completed_reconstruction_validation() {
    let (replay, _oplog, reconstruction) = held_completed_reconstruction().await;
    let target = replay.exhaust_cursor_replay_prefix().await.unwrap();
    let memory = replay_linear_memory();

    let publication = replay
        .run_owned_cursor_op({
            let memory = memory.clone();
            move |state| async move {
                state
                    .with_tx(async |tx| Ok(tx.finish_primary_settling(target, &memory).await?))
                    .await
            }
        })
        .await
        .unwrap();
    assert_eq!(
        publication,
        LivePublicationOutcome::ReconstructionClaimsActive
    );
    assert!(!replay.is_live_published());
    assert_eq!(memory.reconciliation_grant_bytes(1), 2);

    drop(reconstruction);
    assert!(matches!(
        replay
            .finish_settling_to_live(&memory, target)
            .await
            .unwrap(),
        ReplayToLiveOutcome::Live { .. }
    ));
    assert!(replay.is_live_published());
    assert_eq!(memory.reconciliation_grant_bytes(1), 1);
}

#[test]
async fn growing_replay_target_revokes_published_live_state() {
    let oplog = Arc::new(InMemoryOplog::new());
    oplog
        .add(OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        })
        .await
        .unwrap();
    let replay = test_replay_state(
        test_agent_id(),
        oplog.clone(),
        DeletedRegions::default(),
        None,
    )
    .await
    .expect("failed to build replay state");
    assert!(replay.is_live_published());

    let new_target = oplog
        .add(OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        })
        .await
        .unwrap();
    replay
        .set_replay_target(new_target)
        .await
        .expect("failed to grow replay target");

    assert!(replay.has_replay_remaining());
    assert!(
        !replay.is_live_published(),
        "resuming replay must revoke owner live publication"
    );
}

#[test]
async fn growing_replay_target_revokes_an_active_settling_transition() {
    let (replay, oplog, reconstruction) = held_completed_reconstruction().await;
    let linear_memory = replay_linear_memory();
    let transition = tokio::spawn({
        let replay = replay.clone();
        let linear_memory = linear_memory.clone();
        async move { replay.publish_primary_live(&linear_memory).await }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while replay.cursor.transition_phase.load() != ReplayTransitionPhase::Settling {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("primary transition did not enter settling");

    let new_target = oplog
        .add(OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        })
        .await
        .unwrap();
    replay
        .set_replay_target(new_target)
        .await
        .expect("failed to grow replay target while settling");
    drop(reconstruction);

    assert_eq!(
        transition.await.unwrap().unwrap(),
        ReplayToLiveOutcome::ReplayResumed
    );
    assert!(replay.has_replay_remaining());
    assert!(!replay.is_live_published());
    assert_eq!(
        linear_memory.reconciliation_grant_bytes(1),
        2,
        "a revoked settling waiter must not switch linear memory to live"
    );

    let (index, entry) = replay.get_oplog_entry(None).await.unwrap();
    assert_eq!(index, new_target);
    assert!(matches!(entry, OplogEntry::RecoverySucceeded { .. }));
    assert!(matches!(
        replay.publish_primary_live(&linear_memory).await.unwrap(),
        ReplayToLiveOutcome::Live { .. }
    ));
    assert_eq!(
        replay.take_new_replay_events(),
        vec![ReplayEvent::ReplayFinished],
        "target growth must discard the stale ReplayFinished event"
    );
}

#[test]
async fn claim_retried_after_replay_resumed_claims_the_grown_start() {
    let (replay, oplog, reconstruction) = held_completed_reconstruction().await;
    let parent = OplogIndex::from_u64(2);
    let claim = || {
        StartClaim::tool_invocation(
            &HostFunctionName::GolemEntityInvoke,
            &HostFunctionName::GolemToolInvocationRejected,
            &DurableFunctionType::WriteLocal,
            parent,
        )
    };
    assert!(matches!(
        replay.claim_start_or_replay_end(claim()).await.unwrap(),
        ReplayStartClaimOutcome::ReplayEnded
    ));

    let linear_memory = replay_linear_memory();
    let transition = tokio::spawn({
        let replay = replay.clone();
        let linear_memory = linear_memory.clone();
        async move { replay.publish_primary_live(&linear_memory).await }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while replay.cursor.transition_phase.load() != ReplayTransitionPhase::Settling {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("primary transition did not enter settling");

    let grown_start = oplog
        .add(rejected_tool_reconstruction_start(parent))
        .await
        .unwrap();
    replay
        .set_replay_target(grown_start)
        .await
        .expect("failed to grow replay target over a recorded Start");
    drop(reconstruction);
    assert_eq!(
        transition.await.unwrap().unwrap(),
        ReplayToLiveOutcome::ReplayResumed
    );

    match replay.claim_start_or_replay_end(claim()).await.unwrap() {
        ReplayStartClaimOutcome::Claimed { handle, .. } => {
            assert_eq!(handle.start_idx(), grown_start)
        }
        _ => panic!("the retried claim must replay the Start the grown target covers"),
    }
}

#[test]
async fn replay_finished_is_withheld_while_reconstruction_settles() {
    let (replay, _oplog, reconstruction) = held_completed_reconstruction().await;
    let linear_memory = replay_linear_memory();
    let transition = tokio::spawn({
        let replay = replay.clone();
        let linear_memory = linear_memory.clone();
        async move { replay.publish_primary_live(&linear_memory).await }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while replay.cursor.transition_phase.load() != ReplayTransitionPhase::Settling {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("primary transition did not enter settling");

    assert!(
        replay.take_new_replay_events().is_empty(),
        "ReplayFinished must not be consumable before reconstruction validation"
    );
    drop(reconstruction);

    assert!(matches!(
        transition.await.unwrap().unwrap(),
        ReplayToLiveOutcome::Live { .. }
    ));
    assert!(
        replay.take_new_replay_events_for(false).is_empty(),
        "an entity must leave the owner's finalization marker for the primary Store"
    );
    assert_eq!(
        replay.take_new_replay_events(),
        vec![ReplayEvent::ReplayFinished]
    );
}

#[test]
async fn historical_revision_updates_remain_for_root_after_entity_drain() {
    let replay = replay_state_over(vec![remove_retry_policy(), remove_retry_policy()]).await;
    assert!(replay.has_replay_remaining());
    assert!(!replay.is_live_published());
    let update = ReplayEvent::UpdateReplayed {
        new_revision: golem_common::model::component::ComponentRevision::new(2).unwrap(),
    };
    let installed = ReplayEvent::CardInstalled {
        card: stored_test_card(CardId::new()),
        wallet_generation: 1,
    };
    replay
        .cursor
        .pending_replay_events
        .lock()
        .unwrap()
        .extend([update.clone(), installed.clone()]);

    assert_eq!(replay.take_new_replay_events_for(false), vec![installed]);
    assert!(replay.take_new_replay_events_for(false).is_empty());
    assert_eq!(replay.take_new_replay_events_for(true), vec![update]);
    assert!(replay.take_new_replay_events_for(true).is_empty());
    assert!(replay.has_replay_remaining());
}

#[test]
async fn primary_transition_releases_an_incomplete_reconstruction_fence() {
    let parent = OplogIndex::from_u64(2);
    let start = rejected_tool_reconstruction_start(parent);
    let replay = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        start,
    ])
    .await;
    enter_invocation(&replay).await;
    let mut handle = claim_rejected_tool_reconstruction(&replay, parent).await;
    let start_index = handle.start_idx();
    let mut reconstruction = handle
        .take_historical_reconstruction()
        .expect("reconstruction guard");
    let claims = replay.cursor.reconstruction_claims.clone();

    let outcome = tokio::time::timeout(
        Duration::from_secs(1),
        replay.publish_primary_live(&replay_linear_memory()),
    )
    .await
    .expect("incomplete reconstruction deadlocked the primary transition")
    .unwrap();
    assert!(matches!(outcome, ReplayToLiveOutcome::Live { .. }));
    assert!(claims.active_fences().is_empty());
    assert_eq!(claims.active_bodies(), HashSet::from([start_index]));
    assert!(matches!(
        replay.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Incomplete
    ));

    reconstruction.body_settled();
    drop(reconstruction);
    assert!(claims.active_bodies().is_empty());
}

#[test]
async fn target_growth_does_not_misclassify_a_reconstruction_as_incomplete() {
    let parent = OplogIndex::from_u64(2);
    let first_start = rejected_tool_reconstruction_start(parent);
    let second_start = rejected_tool_reconstruction_start(parent);
    let oplog = Arc::new(InMemoryOplog::new());
    oplog
        .add(OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        })
        .await
        .unwrap();
    oplog.add(unpinned_invocation_started()).await.unwrap();
    oplog.add(first_start).await.unwrap();
    oplog.add(second_start).await.unwrap();
    oplog.add(end_for(4, 2)).await.unwrap();
    let replay = test_replay_state(
        test_agent_id(),
        oplog.clone(),
        DeletedRegions::default(),
        None,
    )
    .await
    .expect("failed to build replay state");
    enter_invocation(&replay).await;
    let mut first = claim_rejected_tool_reconstruction(&replay, parent).await;
    let mut first_reconstruction = first
        .take_historical_reconstruction()
        .expect("first reconstruction guard");
    let mut second = claim_rejected_tool_reconstruction(&replay, parent).await;
    let mut second_reconstruction = second
        .take_historical_reconstruction()
        .expect("second reconstruction guard");
    assert!(matches!(
        replay.await_resolution_outcome(second).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));
    second_reconstruction.body_settled();

    let transition = tokio::spawn({
        let replay = replay.clone();
        async move { replay.publish_primary_live(&replay_linear_memory()).await }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while replay.cursor.transition_phase.load() != ReplayTransitionPhase::Settling {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("primary transition did not enter settling");
    tokio::task::yield_now().await;
    assert!(
        !transition.is_finished(),
        "the incomplete candidate bypassed the completed reconstruction fence"
    );

    let new_target = oplog.add(end_for(3, 1)).await.unwrap();
    replay
        .set_replay_target(new_target)
        .await
        .expect("failed to grow replay target with the missing terminal");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), transition)
            .await
            .expect("stale transition did not observe target growth")
            .unwrap()
            .unwrap(),
        ReplayToLiveOutcome::ReplayResumed
    );
    assert!(matches!(
        replay.await_resolution_outcome(first).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));

    first_reconstruction.body_settled();
    drop(first_reconstruction);
    drop(second_reconstruction);
}

#[test]
async fn concurrent_same_target_transitions_are_idempotent() {
    let (replay, _oplog, reconstruction) = held_completed_reconstruction().await;
    let first_memory = replay_linear_memory();
    let second_memory = replay_linear_memory();
    let first = tokio::spawn({
        let replay = replay.clone();
        let linear_memory = first_memory.clone();
        async move { replay.publish_primary_live(&linear_memory).await }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while replay.cursor.transition_phase.load() != ReplayTransitionPhase::Settling {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first primary transition did not enter settling");
    let second = tokio::spawn({
        let replay = replay.clone();
        let linear_memory = second_memory.clone();
        async move { replay.publish_primary_live(&linear_memory).await }
    });

    drop(reconstruction);

    assert!(matches!(
        first.await.unwrap().unwrap(),
        ReplayToLiveOutcome::Live { .. }
    ));
    assert!(matches!(
        second.await.unwrap().unwrap(),
        ReplayToLiveOutcome::Live { .. }
    ));
    assert_eq!(first_memory.reconciliation_grant_bytes(1), 1);
    assert_eq!(second_memory.reconciliation_grant_bytes(1), 1);
    assert!(replay.is_live_published());
}

#[test]
async fn old_settler_cannot_publish_a_grown_target() {
    let (replay, oplog, reconstruction) = held_completed_reconstruction().await;
    let old_target = replay.exhaust_cursor_replay_prefix().await.unwrap();
    let new_target = oplog
        .add(OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        })
        .await
        .unwrap();
    replay
        .set_replay_target(new_target)
        .await
        .expect("failed to grow replay target while settling");
    let second_target = replay.exhaust_cursor_replay_prefix().await.unwrap();
    assert_eq!(second_target, new_target);
    drop(reconstruction);

    let stale_memory = replay_linear_memory();
    let stale_publication = replay
        .run_owned_cursor_op({
            let stale_memory = stale_memory.clone();
            move |state| async move {
                state
                    .with_tx(async |tx| {
                        Ok(tx
                            .finish_primary_settling(old_target, &stale_memory)
                            .await?)
                    })
                    .await
            }
        })
        .await
        .unwrap();
    assert_eq!(stale_publication, LivePublicationOutcome::ReplayResumed);
    assert_eq!(stale_memory.reconciliation_grant_bytes(1), 2);

    let current_memory = replay_linear_memory();
    let current_publication = replay
        .run_owned_cursor_op({
            let current_memory = current_memory.clone();
            move |state| async move {
                state
                    .with_tx(async |tx| {
                        Ok(tx
                            .finish_primary_settling(second_target, &current_memory)
                            .await?)
                    })
                    .await
            }
        })
        .await
        .unwrap();
    assert_eq!(current_publication, LivePublicationOutcome::Published);
    assert_eq!(current_memory.reconciliation_grant_bytes(1), 1);
    assert!(replay.is_live_published());
}

#[test]
async fn owner_failure_wins_when_reconstruction_barrier_is_already_empty() {
    let oplog = Arc::new(InMemoryOplog::new());
    oplog
        .add(OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        })
        .await
        .unwrap();
    let owner_operations = crate::durable_host::tool::operation::OwnerToolOperations::new();
    let horizon = oplog.current_oplog_index().await;
    let replay = ReplayState::new_for_owner(
        None,
        test_agent_id(),
        oplog,
        DeletedRegions::default(),
        None,
        owner_operations.clone(),
        horizon,
        None,
        false,
        ReplayOverlap::SERIAL,
    )
    .await
    .expect("failed to build replay state");
    owner_operations
        .select_owner_failure(
            crate::durable_host::tool::operation::OwnerFailureWinner::Infrastructure(
                WorkerExecutorError::runtime("ready owner failure"),
            ),
        )
        .await;

    let error = replay
        .test_wait_for_reconstruction_fences()
        .await
        .expect_err("biased barrier must prefer a ready owner failure");
    assert!(error.to_string().contains("ready owner failure"));
}

#[test]
async fn owner_lifecycle_change_during_reconstruction_remains_an_interrupt() {
    let oplog = Arc::new(InMemoryOplog::new());
    oplog
        .add(OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        })
        .await
        .unwrap();
    let owner_operations = crate::durable_host::tool::operation::OwnerToolOperations::new();
    let horizon = oplog.current_oplog_index().await;
    let replay = ReplayState::new_for_owner(
        None,
        test_agent_id(),
        oplog,
        DeletedRegions::default(),
        None,
        owner_operations.clone(),
        horizon,
        None,
        false,
        ReplayOverlap::SERIAL,
    )
    .await
    .expect("failed to build replay state");
    owner_operations
        .select_owner_failure(
            crate::durable_host::tool::operation::OwnerFailureWinner::Lifecycle(
                InterruptKind::Restart,
            ),
        )
        .await;

    let error = replay
        .test_wait_for_reconstruction_fences()
        .await
        .expect_err("owner lifecycle change must interrupt reconstruction");
    assert_eq!(
        error,
        WorkerExecutorError::Interrupted {
            kind: InterruptKind::Restart
        }
    );
}

#[test]
#[test_r::timeout("10s")]
async fn owner_restart_interrupts_claim_and_delivery_behind_an_unconsumed_marker() {
    use crate::durable_host::tool::operation::{OwnerFailureWinner, OwnerToolOperations};

    for already_failed in [false, true] {
        let oplog = Arc::new(InMemoryOplog::new());
        *oplog.entries.lock().unwrap() = vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_now(),
            start_now(),
            end_for(2, 42),
            end_for(3, 43),
            delivered_for(2),
            delivered_for(3),
            start_now(),
            end_for(8, 44),
        ];
        let owner = OwnerToolOperations::new();
        let horizon = oplog.current_oplog_index().await;
        let replay = ReplayState::new_for_owner(
            None,
            test_agent_id(),
            oplog,
            DeletedRegions::default(),
            None,
            owner.clone(),
            horizon,
            None,
            false,
            ReplayOverlap::SERIAL,
        )
        .await
        .unwrap();
        for _ in 0..2 {
            let call = replay
                .claim_concurrent_start(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .await
                .unwrap();
            replay.await_resolution(call).await.unwrap();
        }
        if already_failed {
            owner
                .select_owner_failure(OwnerFailureWinner::Lifecycle(InterruptKind::Restart))
                .await;
        }
        let mut claim = Box::pin(replay.claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ));
        let mut delivery = Box::pin(replay.await_completion_delivery(
            OplogIndex::from_u64(3),
            OplogIndex::from_u64(7),
            None,
        ));
        if !already_failed {
            assert_pending(&mut claim, "claim beyond another call's delivery marker").await;
            assert!(
                tokio::time::timeout(Duration::from_millis(50), delivery.as_mut())
                    .await
                    .is_err(),
                "delivery must wait for the earlier call's marker"
            );
            owner
                .select_owner_failure(OwnerFailureWinner::Lifecycle(InterruptKind::Restart))
                .await;
        }
        assert!(matches!(
            claim.await,
            Err(WorkerExecutorError::Interrupted {
                kind: InterruptKind::Restart
            })
        ));
        assert!(matches!(
            delivery.await,
            Err(WorkerExecutorError::Interrupted {
                kind: InterruptKind::Restart
            })
        ));
        assert_eq!(replay.last_replayed_index(), OplogIndex::from_u64(5));
    }
}

#[test]
#[test_r::timeout("10s")]
async fn owner_lifecycle_interrupts_scope_resolution_without_crossing_delivery() {
    use crate::durable_host::tool::operation::{OwnerFailureWinner, OwnerToolOperations};

    for kind in [
        InterruptKind::Restart,
        InterruptKind::Jump,
        InterruptKind::ShardLost,
    ] {
        for hold_gate in [false, true] {
            let oplog = Arc::new(InMemoryOplog::new());
            *oplog.entries.lock().unwrap() = vec![
                OplogEntry::RecoverySucceeded {
                    timestamp: Timestamp::now_utc(),
                },
                batched_scope_start(),
                start_now(),
                end_for(3, 43),
                delivered_for(3),
                batched_scope_end(2),
            ];
            let owner = OwnerToolOperations::new();
            let horizon = oplog.current_oplog_index().await;
            let replay = ReplayState::new_for_owner(
                None,
                test_agent_id(),
                oplog,
                DeletedRegions::default(),
                None,
                owner.clone(),
                horizon,
                None,
                false,
                ReplayOverlap::SERIAL,
            )
            .await
            .unwrap();
            let (_, scope) = replay
                .claim_scope_start(
                    &HostFunctionName::Custom("<scope:batched-write>".to_string()),
                    &DurableFunctionType::WriteRemote,
                    None,
                )
                .await
                .unwrap();
            let sibling = replay
                .claim_concurrent_start(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .await
                .unwrap();
            replay.await_resolution(sibling).await.unwrap();
            let gate = if hold_gate {
                Some(replay.cursor.advance_gate.clone().lock_owned().await)
            } else {
                None
            };
            let mut resolution = Box::pin(replay.await_resolution_outcome(scope));
            assert_pending(&mut resolution, "scope End behind another call's delivery").await;
            owner
                .select_owner_failure(OwnerFailureWinner::Lifecycle(kind))
                .await;
            assert_eq!(
                resolution.await.unwrap_err(),
                WorkerExecutorError::Interrupted { kind }
            );
            assert_eq!(replay.last_replayed_index(), OplogIndex::from_u64(4));
            assert!(!replay.at_replay_tail());
            drop(gate);
        }
    }
}

#[test]
#[test_r::timeout("10s")]
async fn cancelled_owner_failure_unregister_keeps_historical_fence() {
    use crate::durable_host::tool::operation::{OwnerFailureWinner, OwnerToolOperations};

    let parent = OplogIndex::from_u64(2);
    let start = rejected_tool_reconstruction_start(parent);
    let oplog = Arc::new(InMemoryOplog::new());
    *oplog.entries.lock().unwrap() = vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        start,
        remove_retry_policy(),
        end_for(3, 1),
        remove_retry_policy(),
    ];
    let owner = OwnerToolOperations::new();
    let horizon = oplog.current_oplog_index().await;
    let replay = ReplayState::new_for_owner(
        None,
        test_agent_id(),
        oplog,
        DeletedRegions::default(),
        None,
        owner.clone(),
        horizon,
        None,
        false,
        ReplayOverlap::SERIAL,
    )
    .await
    .unwrap();
    enter_invocation(&replay).await;
    let handle = claim_rejected_tool_reconstruction(&replay, parent).await;
    let start_index = handle.start_idx();
    let claims = replay.cursor.reconstruction_claims.clone();
    let mut resolution = Box::pin(replay.await_resolution_outcome(handle));
    assert_pending(
        &mut resolution,
        "historical resolution at positional blocker",
    )
    .await;
    let state = replay.cursor.state.lock().await;
    assert!(state.starts.is_awaited(start_index));
    owner
        .select_owner_failure(OwnerFailureWinner::Lifecycle(InterruptKind::Restart))
        .await;
    assert!(futures::poll!(resolution.as_mut()).is_pending());
    drop(resolution);
    assert_eq!(claims.active_bodies(), HashSet::from([start_index]));
    assert_eq!(claims.active_fences(), HashSet::from([start_index]));
    drop(state);
    replay.fence_owned_cursor_ops().await.unwrap();
    claims.wait_for_fences().await;
    replay.ensure_reconstruction_claims_empty().unwrap();
    assert!(
        !replay
            .cursor
            .state
            .lock()
            .await
            .starts
            .is_pending(start_index)
    );
    assert_eq!(replay.last_replayed_index(), start_index);
}

#[test]
async fn owner_failure_during_final_classification_prevents_live_publication() {
    let (replay, _oplog, reconstruction) = held_completed_reconstruction().await;
    let linear_memory = replay_linear_memory();
    let entered = Arc::new(tokio::sync::Barrier::new(2));
    let release = Arc::new(tokio::sync::Barrier::new(2));
    *replay.cursor.primary_publication_gate.lock().unwrap() =
        Some((entered.clone(), release.clone()));

    let transition = tokio::spawn({
        let replay = replay.clone();
        let linear_memory = linear_memory.clone();
        async move { replay.publish_primary_live(&linear_memory).await }
    });
    drop(reconstruction);
    entered.wait().await;

    replay
        .cursor
        .owner_tool_operations
        .select_owner_failure(
            crate::durable_host::tool::operation::OwnerFailureWinner::Infrastructure(
                WorkerExecutorError::runtime("owner failed before live publication"),
            ),
        )
        .await;
    release.wait().await;

    let error = transition
        .await
        .unwrap()
        .expect_err("owner failure must defeat final live publication");
    assert!(
        error
            .to_string()
            .contains("owner failed before live publication")
    );
    assert!(!replay.is_live_published());
    assert!(replay.take_new_replay_events().is_empty());
    assert_eq!(linear_memory.reconciliation_grant_bytes(1), 2);
}

#[test]
async fn permission_events_replay_after_invocation_wallet_pin() {
    let owned_agent_id = test_agent_id();
    let derived_card = stored_test_card(CardId::new());
    let wallet_pin = InvocationWalletPin {
        wallet_token: WalletVersionToken {
            wallet_id_hash: CardHolder::Agent(AgentCardHolder {
                environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
                agent_id: owned_agent_id.agent_id,
            })
            .wallet_id_hash(),
            generation: 0,
        },
        pinned_card_ids: Vec::new(),
        scope_card_id: Some(CardId::new()),
    };
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        remove_retry_policy(),
        invocation_started(wallet_pin.clone()),
        OplogEntry::CardDerived {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            card: Box::new(derived_card.clone()),
            wallet_generation: 0,
            transfer_id: None,
        },
        start_now(),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let replay_state = test_replay_state(owned_agent_id, oplog, DeletedRegions::default(), None)
        .await
        .expect("failed to build replay state");

    let invocation = replay_state
        .get_oplog_entry_agent_invocation_started()
        .await
        .expect("failed to replay invocation start")
        .expect("expected invocation start");
    assert_eq!(invocation.wallet_pin, wallet_pin.clone());
    assert_eq!(
        replay_state
            .pending_card_derivation(derived_card.card_id())
            .await,
        Some((derived_card.clone(), 0))
    );
    assert_eq!(
        replay_state.take_new_replay_events(),
        vec![
            ReplayEvent::InvocationWalletPinned {
                oplog_index: OplogIndex::from_u64(2),
                wallet_pin,
            },
            ReplayEvent::CardDerived {
                card: derived_card,
                wallet_generation: 0,
            },
        ]
    );
}

#[test]
async fn selected_snapshot_leaves_only_post_snapshot_invocation_pin_for_root() {
    let pin = InvocationWalletPin {
        wallet_token: WalletVersionToken {
            wallet_id_hash: [3; 32],
            generation: 7,
        },
        pinned_card_ids: Vec::new(),
        scope_card_id: None,
    };
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        remove_retry_policy(),
        invocation_started(pin.clone()),
        OplogEntry::Snapshot {
            timestamp: Timestamp::now_utc(),
            data: OplogPayload::Inline(Box::new(Vec::new())),
            mime_type: "application/octet-stream".to_string(),
            active_cards: Vec::new(),
            wallet_generation: 7,
            filesystem_snapshot: None,
            bootstrap: None,
            parked_invocations: 0,
        },
        invocation_started(pin.clone()),
        start_now(),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let replay = test_replay_state(
        test_agent_id(),
        oplog,
        DeletedRegions::from_regions([OplogRegion::from_range(2..=3)]),
        Some(OplogIndex::from_u64(3)),
    )
    .await
    .unwrap();
    let invocation = replay
        .get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(invocation.wallet_pin, pin);
    assert!(replay.take_new_replay_events_for(false).is_empty());
    assert_eq!(
        replay.take_new_replay_events_for(true),
        vec![ReplayEvent::InvocationWalletPinned {
            oplog_index: OplogIndex::from_u64(4),
            wallet_pin: pin,
        }]
    );
    assert!(replay.take_new_replay_events_for(true).is_empty());
}

#[test]
async fn recorded_success_replays_without_live_expiry_or_authority_inputs() {
    let card_id = CardId::new();
    let mut card = stored_test_card(card_id);
    let StoredCard::Concrete(card_data) = &mut card else {
        unreachable!("the test fixture always creates a concrete card");
    };
    card_data.expires_at = Some(jiff::Timestamp::UNIX_EPOCH);

    // ReplayState's complete input is this oplog. In particular, it has no clock, card service,
    // effective surface, or authorization callback. An already-expired card therefore remains a
    // recorded installation until a recorded removal is encountered, and cannot invalidate the
    // recorded successful operation that follows it.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        OplogEntry::CardInstalled {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            queued_event_index: None,
            card: Box::new(card.clone()),
            wallet_generation: 7,
        },
        custom_start("durable-operation", 41, None, 1),
        custom_end(4, 42),
    ])
    .await;
    enter_invocation(&rs).await;

    let claimed = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("durable-operation".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(1),
    )
    .await
    .expect("recorded durable operation must be claimable");
    match rs
        .await_resolution_outcome(claimed.handle)
        .await
        .expect("recorded durable operation must resolve")
    {
        ResolutionOutcome::Resolved(Resolution::Completed { response, .. }) => {
            assert_eq!(
                inline_response(response.unwrap()),
                HostResponse::Custom(42.into_typed_schema_value().unwrap())
            );
        }
        other => panic!("expected the recorded successful result, got {other:?}"),
    }

    assert!(rs.at_replay_tail());
    assert!(matches!(
        rs.publish_primary_live(&replay_linear_memory())
            .await
            .unwrap(),
        ReplayToLiveOutcome::Live { .. }
    ));
    assert_eq!(
        rs.take_new_replay_events(),
        vec![
            ReplayEvent::InvocationWalletPinned {
                oplog_index: OplogIndex::from_u64(2),
                wallet_pin: unpinned_wallet_pin(),
            },
            ReplayEvent::CardInstalled {
                card,
                wallet_generation: 7,
            },
            ReplayEvent::ReplayFinished,
        ],
        "replay must preserve recorded admission state and must not synthesize expiry"
    );
}

#[test]
async fn permission_events_are_recovered_from_skipped_regions() {
    let transfer_id = Uuid::new_v4();
    let source_card_id = CardId::new();
    let card = stored_test_card(CardId::new());
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: golem_common::model::environment::EnvironmentId(uuid::Uuid::nil()),
        agent_id: test_agent_id().agent_id,
    });
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        remove_retry_policy(),
        OplogEntry::CardTransferred {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            transfer_id,
            source_card_id,
            installed_card_id: card.card_id(),
            target_holder: target_holder.clone(),
            card: Box::new(card.clone()),
            target_wallet_generation: 1,
        },
        start_now(),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let skipped = DeletedRegions::from_regions([OplogRegion::from_range(2..=2)]);
    let replay_state = test_replay_state(test_agent_id(), oplog, skipped, None)
        .await
        .expect("failed to build replay state");

    assert_eq!(
        replay_state.take_new_replay_events(),
        vec![ReplayEvent::CardTransferred {
            transfer_id,
            source_card_id,
            installed_card_id: card.card_id(),
            target_holder,
            card,
            target_wallet_generation: 1,
        }]
    );
}

#[test]
async fn snapshot_prefix_suppresses_replayed_permission_events() {
    let card = stored_test_card(CardId::new());
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        remove_retry_policy(),
        OplogEntry::CardInstalled {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            queued_event_index: None,
            card: Box::new(card),
            wallet_generation: 1,
        },
        start_now(),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let skipped = DeletedRegions::from_regions([OplogRegion::from_range(2..=2)]);
    let replay_state = test_replay_state(
        test_agent_id(),
        oplog,
        skipped,
        Some(OplogIndex::from_u64(2)),
    )
    .await
    .expect("failed to build replay state");

    assert!(replay_state.take_new_replay_events().is_empty());
}

#[test]
async fn snapshot_start_captures_retained_evidence_but_excludes_replaced_metadata() {
    // 1..=4: an attachment write and its observation, 5..=8: a delivered call and a guest
    // stream observation, 9: the snapshot. 10..=13 repeat the call and the observation.
    let mut entries = attachment_index_fixture(OplogPayload::Inline(Box::new(b"abc".to_vec())));
    entries.extend([
        start_now(),
        end_for(5, 40),
        delivered_for(5),
        consumer_observation(0, true, false),
        remove_retry_policy(),
        start_now(),
        end_for(10, 41),
        delivered_for(10),
        consumer_observation(1, true, false),
    ]);
    let snapshot = OplogIndex::from_u64(9);
    let skipped_prefix =
        |prefix_end: u64| DeletedRegions::from_regions([OplogRegion::from_range(2..=prefix_end)]);
    let build = async |skipped: DeletedRegions, snapshot_end: Option<OplogIndex>| {
        let oplog = Arc::new(InMemoryOplog::new());
        *oplog.entries.lock().unwrap() = entries.clone();
        let replay = test_replay_state(test_agent_id(), oplog.clone(), skipped, snapshot_end)
            .await
            .unwrap();
        let reads = oplog.reads.lock().unwrap().clone();
        (replay, reads)
    };
    let reads_prefix = |reads: &[OplogIndex]| {
        reads
            .iter()
            .any(|index| (2..=snapshot.as_u64()).contains(&index.as_u64()))
    };

    let (from_snapshot, reads) = build(skipped_prefix(9), Some(snapshot)).await;
    // Consumer re-observation needs the original session below the metadata floor.
    // A retained Start is neither session evidence nor a returned invocation.
    let history = &from_snapshot.cursor.history;
    assert!(
        history
            .session(OplogIndex::from_u64(10))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        history
            .returned(OplogIndex::from_u64(10))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        reads,
        (1..=13).map(OplogIndex::from_u64).collect::<Vec<_>>()
    );
    assert!(
        from_snapshot
            .cursor
            .history
            .session(OplogIndex::from_u64(8))
            .await
            .unwrap()
            .is_some()
    );
    // Without a snapshot, and with a snapshot whose prefix is not fully skipped, the history
    // before it is replayed, so its metadata is scanned.
    let (without_snapshot, reads) = build(skipped_prefix(9), None).await;
    assert!(reads_prefix(&reads));
    let (uncovered, reads) = build(skipped_prefix(4), Some(snapshot)).await;
    assert!(reads_prefix(&reads));
    assert_eq!(
        uncovered.cursor.completion_markers.lock().unwrap().by_start,
        HashMap::from([
            (
                OplogIndex::from_u64(5),
                CompletionMarker::Delivered(OplogIndex::from_u64(7))
            ),
            (
                OplogIndex::from_u64(10),
                CompletionMarker::Delivered(OplogIndex::from_u64(12))
            ),
        ])
    );

    for replay in [&from_snapshot, &without_snapshot] {
        assert_eq!(
            replay.cursor.completion_markers.lock().unwrap().by_start,
            HashMap::from([(
                OplogIndex::from_u64(10),
                CompletionMarker::Delivered(OplogIndex::from_u64(12))
            )])
        );
        assert_eq!(
            *replay.cursor.stream_observations.lock().unwrap(),
            std::collections::BTreeMap::from([(
                OplogIndex::from_u64(13),
                StreamObservationOwner {
                    parent: None,
                    invocation: None,
                }
            )])
        );
        let attachments = replay.cursor.tool_attachment_reconstruction.lock().unwrap();
        assert!(attachments.accepted.is_empty());
        assert!(attachments.logical_observations.is_empty());
        assert!(attachments.pending_writes.is_empty());
    }
    {
        let attachments = from_snapshot
            .cursor
            .tool_attachment_reconstruction
            .lock()
            .unwrap();
        assert!(attachments.history.writes.is_empty());
        assert!(attachments.history.observations.is_empty());
        assert_eq!(
            attachments.starts.keys().copied().collect::<Vec<_>>(),
            vec![OplogIndex::from_u64(10)]
        );
    }

    let call = from_snapshot
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match from_snapshot.await_resolution(call).await.unwrap() {
        Resolution::Completed {
            end_idx,
            delivery_marker,
            ..
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(11));
            assert_eq!(delivery_marker, Some(OplogIndex::from_u64(12)));
        }
        other => panic!("expected a completion delivered at its marker, got {other:?}"),
    }
}

fn stdout_log(message: &str) -> OplogEntry {
    OplogEntry::Log {
        timestamp: Timestamp::now_utc(),
        invocation: None,
        parent_start_index: None,
        level: LogLevel::Stdout,
        context: "stdout".to_string(),
        message: message.to_string(),
        trace_context: None,
    }
}

/// Identical log entries persisted multiple times since the last non-hint entry must each be
/// deduplicated exactly once on re-run: the seen-log collection is a counted multiset, not a
/// set. Large or repetitive stdout output regularly produces identical consecutive chunks, so
/// losing multiplicity would re-persist all but the first occurrence on every recovery.
#[test]
async fn seen_log_tracks_multiplicity_of_identical_entries() {
    // All entries are hints: constructing the replay state skips them all and records the
    // log hashes.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        stdout_log("X"),
        stdout_log("X"),
        stdout_log("X"),
        stdout_log("Y"),
    ])
    .await;

    for remaining in (1..=3).rev() {
        assert!(
            rs.seen_log(LogLevel::Stdout, "stdout", "X").await,
            "X must still be seen with {remaining} unmatched occurrence(s) left"
        );
        rs.remove_seen_log(LogLevel::Stdout, "stdout", "X").await;
    }
    assert!(
        !rs.seen_log(LogLevel::Stdout, "stdout", "X").await,
        "all three occurrences of X are matched"
    );

    // Removing more occurrences than were recorded must not underflow or affect others.
    rs.remove_seen_log(LogLevel::Stdout, "stdout", "X").await;
    assert!(!rs.seen_log(LogLevel::Stdout, "stdout", "X").await);
    assert!(rs.seen_log(LogLevel::Stdout, "stdout", "Y").await);
    rs.remove_seen_log(LogLevel::Stdout, "stdout", "Y").await;
    assert!(!rs.seen_log(LogLevel::Stdout, "stdout", "Y").await);
}

#[test]
async fn resolution_readiness_preserves_positional_entries_and_retained_tails() {
    for with_positional_entry in [false, true] {
        for completed in [false, true] {
            let mut entries = vec![
                OplogEntry::RecoverySucceeded {
                    timestamp: Timestamp::now_utc(),
                },
                start_now(),
            ];
            if with_positional_entry {
                entries.push(remove_retry_policy());
            }
            if completed {
                entries.push(end_for(2, 37));
                entries.push(remove_retry_policy()); // Ready terminal need not be the replay tail.
            }
            let rs = replay_state_over(entries).await;
            let handle = rs
                .claim_concurrent_start(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .await
                .unwrap();
            assert_eq!(
                rs.resolution_ready(&handle).await.unwrap(),
                !with_positional_entry
            );
            if with_positional_entry {
                assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(2));
                assert!(!rs.resolution_ready(&handle).await.unwrap());
                let (index, entry) = rs.get_oplog_entry(None).await.unwrap();
                assert_eq!(index, OplogIndex::from_u64(3));
                assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
                assert!(rs.resolution_ready(&handle).await.unwrap());
            }
            let outcome = rs.await_resolution_outcome(handle).await.unwrap();
            match outcome {
                ResolutionOutcome::Incomplete => assert!(!completed),
                ResolutionOutcome::Resolved(Resolution::Completed { response, .. }) => {
                    assert!(completed);
                    assert!(matches!(
                        inline_response(response.unwrap()),
                        HostResponse::MonotonicClockTimestamp(
                            HostResponseMonotonicClockTimestamp { nanos: 37 }
                        )
                    ));
                    assert!(matches!(
                        rs.get_oplog_entry(None).await.unwrap().1,
                        OplogEntry::RemoveRetryPolicy { .. }
                    ));
                }
                other => panic!("unexpected resolution: {other:?}"),
            }
        }
    }
}

#[test]
async fn claim_and_await_resolves_completed() {
    // [RecoverySucceeded, Start, End]
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle.start_idx(), OplogIndex::from_u64(2));

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed {
            end_idx, response, ..
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(3));
            assert!(response.is_some());
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn start_claim_reports_replay_ended_when_cursor_is_live() {
    let rs = replay_state_over(vec![OplogEntry::RecoverySucceeded {
        timestamp: Timestamp::now_utc(),
    }])
    .await;

    let outcome = rs
        .claim_start_or_replay_end(StartClaim::unowned(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ))
        .await
        .unwrap();

    assert!(matches!(outcome, ReplayStartClaimOutcome::ReplayEnded));
}

#[test]
#[test_r::timeout("30s")]
async fn accepted_start_notification_survives_cancelled_claim_waiter() {
    let entry = start_now();
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        entry.clone(),
        end_for(2, 42),
    ])
    .await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let lock = rs.cursor.state.lock().await;
    let mut claim = Box::pin(rs.claim_start_for_store_observed(
        StartClaim::unowned(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ),
        false,
        move |index, entry| {
            tx.send((index, entry.clone())).unwrap();
        },
    ));
    assert!(futures::poll!(claim.as_mut()).is_pending());
    drop(claim);
    assert!(rx.try_recv().is_err());
    drop(lock);
    let (index, recorded) = rx.recv().await.unwrap();
    assert_eq!(index, OplogIndex::from_u64(2));
    assert_eq!(recorded, persisted_entry(&entry));
    rs.fence_owned_cursor_ops().await.unwrap();
    assert!(rx.try_recv().is_err());
}

#[test]
async fn missing_start_claim_remains_divergence_while_replaying() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
    ])
    .await;

    let result = rs
        .claim_start_or_replay_end(StartClaim::unowned(
            &HostFunctionName::Custom("missing".to_string()),
            &DurableFunctionType::ReadLocal,
        ))
        .await;
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("missing Start must not be accepted while replay remains active"),
    };

    assert!(
        format!("{error}").contains("missing"),
        "missing replay claim must remain strict divergence: {error}"
    );
}

/// A missing `Start` diverges at the first unconsumed entry that the claim would consume: past
/// the `Start` claimed before it and past the hint between them.
#[test]
async fn missing_start_divergence_names_the_entry_behind_a_hint() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        stdout_log("between"),
        remove_retry_policy(),
    ])
    .await;
    let claimed = rs
        .claim_start_or_replay_end(StartClaim::unowned(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ))
        .await
        .unwrap();
    assert!(matches!(claimed, ReplayStartClaimOutcome::Claimed { .. }));

    let missing = HostFunctionName::Custom("missing".to_string());
    let Err(error) = rs
        .claim_start_or_replay_end(StartClaim::unowned(
            &missing,
            &DurableFunctionType::ReadLocal,
        ))
        .await
    else {
        panic!("a claim with no recorded Start must diverge");
    };
    assert_entry_divergence(&error, 4, "RemoveRetryPolicy", missing);
}

/// A claim whose invocation id belongs to a recorded `Start` further ahead diverges at that
/// `Start`, not at the entry at the cursor.
#[test]
async fn same_invocation_id_divergence_names_the_start_ahead() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        remove_retry_policy(),
        custom_start("recorded", 1, None, 5),
    ])
    .await;

    let Err(error) = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("claimed".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(5),
    )
    .await
    else {
        panic!("a Start with the claim's own invocation id must not be skipped");
    };
    assert_start_divergence(
        &error,
        3,
        HostFunctionName::Custom("recorded".to_string()),
        HostFunctionName::Custom("claimed".to_string()),
        &[StartIdentityField::FunctionName],
    );
}

#[test]
async fn start_claim_reports_matching_deleted_region_while_replay_continues() {
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(1),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let skipped = DeletedRegions::from_regions([OplogRegion::from_range(2..=2)]);
    let rs = test_replay_state(test_agent_id(), oplog, skipped, None)
        .await
        .unwrap();

    let outcome = rs
        .claim_start_or_replay_end(StartClaim::unowned(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ))
        .await
        .unwrap();

    assert!(matches!(
        outcome,
        ReplayStartClaimOutcome::DeletedRegion { .. }
    ));
}

/// The skipped region of a snapshot starts at index 2 and can hold the retained start. A claim
/// that misses reads the region from the retained start, so it finds the matching `Start` in the
/// retained part of the region. The replay recovers from the snapshot at the end of the region,
/// so its metadata scan starts after the region.
#[test]
async fn start_claim_reads_a_skipped_region_from_the_retained_start() {
    use crate::services::oplog::retention::test_oplog::{RetainedOplog, idx};

    let retained = RetainedOplog::new().await;
    retained
        .add([
            retained.create_entry(),
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_now(),
            start_with_parent(1),
        ])
        .await;
    retained.advance(3).await;
    let skipped = DeletedRegions::from_regions([OplogRegion::from_range(2..=3)]);
    let rs = test_replay_state(
        retained.owned_agent_id.clone(),
        retained.open().await,
        skipped,
        Some(idx(3)),
    )
    .await
    .unwrap();

    let outcome = rs
        .claim_start_or_replay_end(StartClaim::unowned(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ))
        .await
        .unwrap();

    assert!(matches!(
        outcome,
        ReplayStartClaimOutcome::DeletedRegion { start_index } if start_index == idx(3)
    ));
}

#[test]
async fn identity_claim_includes_replay_target_after_full_scan_chunk() {
    let mut entries = Vec::with_capacity(CHUNK_SIZE as usize + 2);
    entries.push(OplogEntry::RecoverySucceeded {
        timestamp: Timestamp::now_utc(),
    });
    entries.extend((0..CHUNK_SIZE).map(|_| OplogEntry::RecoverySucceeded {
        timestamp: Timestamp::now_utc(),
    }));
    entries.push(start_now());
    let target = OplogIndex::from_u64(entries.len() as u64);
    let rs = replay_state_over(entries).await;

    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    assert_eq!(handle.start_idx(), target);
}

#[test]
async fn typed_claim_mismatch_does_not_leak_pending() {
    // A typed claim whose expected type does not match the recorded Start must fail AND drop the
    // resolver receiver that the claim registered, so no stale awaiter leaks.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
    ])
    .await;
    let err = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::WriteRemote, // recorded is ReadLocal
        )
        .await
        .unwrap_err();
    assert!(
        format!("{err}").contains("WriteRemote"),
        "the error must spell out the mismatched expected identity, got: {err}"
    );
    let internal = rs.cursor.state.lock().await;
    assert!(
        !internal.starts.is_pending(OplogIndex::from_u64(2)),
        "failed typed claim must not leave a pending awaiter"
    );
}

#[test]
async fn predicate_probe_retains_unclaimed_start_and_drains_awaited_terminals() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(A=2→4), End(B=3→5)] — after claiming A, the cursor head
    // is the still-unclaimed, non-terminal Start(B). A read whose predicate fails must not steal
    // Start(B) (only B's owner may claim it) and must not park on it either (B's owner may need
    // the Store the reader holds): it retains B, keeps draining, routes End(A) to A's awaiter and
    // keeps End(B) with the retained Start for B's later claim.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(2, 42),
        end_for(3, 43),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let start_idx = handle.start_idx();

    let speculative = rs.try_get_oplog_entry(|_| false).await.unwrap();
    assert!(speculative.is_none());
    assert_eq!(
        rs.last_replayed_index(),
        OplogIndex::from_u64(5),
        "the probe must drain past the retained Start(B) and both terminals"
    );
    assert!(rs.has_unclaimed_retained_starts());
    {
        let internal = rs.cursor.state.lock().await;
        assert!(
            !internal.starts.is_pending(start_idx),
            "End(A) drained by the probe must resolve A's awaiter"
        );
        assert!(
            !internal.starts.is_pending(OplogIndex::from_u64(3)),
            "the probe must not claim Start(B) on behalf of its owner"
        );
    }
    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }

    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));
    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(5)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(!rs.has_unclaimed_retained_starts());
}

#[test]
async fn speculative_rollback_does_not_apply_side_effects() {
    // A speculative read whose predicate fails rolls the cursor back AND applies none of the
    // entry's commit-only side effects. An `AgentInvocationStarted` records its wallet pin
    // replay event only when permanently consumed; a rolled-back read must not.
    let pin = InvocationWalletPin {
        wallet_token: WalletVersionToken {
            wallet_id_hash: [5; 32],
            generation: 7,
        },
        pinned_card_ids: Vec::new(),
        scope_card_id: None,
    };
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        invocation_started(pin.clone()),
        remove_retry_policy(),
    ])
    .await;

    let probe = rs.try_get_oplog_entry(|_| false).await.unwrap();
    assert!(probe.is_none());
    assert!(
        rs.cursor.pending_replay_events.lock().unwrap().is_empty(),
        "rolled-back speculative read must not apply the invocation wallet pin side effect"
    );

    // The committed consume does apply the side effect.
    let (idx, _) = rs.try_get_oplog_entry(|_| true).await.unwrap().unwrap();
    assert_eq!(idx, OplogIndex::from_u64(2));
    assert_eq!(
        *rs.cursor.pending_replay_events.lock().unwrap(),
        vec![ReplayEvent::InvocationWalletPinned {
            oplog_index: OplogIndex::from_u64(2),
            wallet_pin: pin,
        }],
        "committed read must apply the invocation wallet pin side effect"
    );
}

#[test]
async fn error_hint_between_start_and_end_resolves() {
    // [RecoverySucceeded, Start, Error{retry_from: Start}, End] — Error is a hint, skipped transparently.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        OplogEntry::error(
            None,
            OplogErrorKind::Invocation,
            Some(replayed_invocation_id()),
            AgentError::TransientError("boom".to_string()),
            OplogIndex::from_u64(2),
            None,
            None,
            None,
        ),
        end_for(2, 42),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn snapshot_confirmed_hint_between_start_and_end_resolves() {
    // [RecoverySucceeded, Start, SnapshotConfirmed, End] — SnapshotConfirmed is a hint, skipped transparently.
    // A non-hint entry in that position would park the resolution, so the wait is bounded.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        OplogEntry::snapshot_confirmed(FilesystemSnapshotName::periodic()).rounded(),
        end_for(2, 42),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    let resolution = tokio::time::timeout(Duration::from_secs(5), rs.await_resolution(handle))
        .await
        .expect("resolution must not block on a SnapshotConfirmed hint entry")
        .unwrap();
    match resolution {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn dangling_start_without_end_errors() {
    // [RecoverySucceeded, Start] — eager Start with no matching End/Cancelled (crash window).
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    let err = rs.await_resolution(handle).await.unwrap_err();
    let message = format!("{err}");
    assert!(
        message.contains("no matching End/Cancelled"),
        "unexpected error: {message}"
    );
}

#[test]
async fn lone_start_reports_incomplete_outcome_and_unregisters() {
    // [RecoverySucceeded, Start] — same crash window as above, but via the outcome-returning API: the lone
    // committed Start (no End) must be reported as Incomplete (not an error), and the stale
    // resolver registration must be dropped so it cannot leak.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let start_idx = handle.start_idx();

    match rs.await_resolution_outcome(handle).await.unwrap() {
        ResolutionOutcome::Incomplete => {}
        other => panic!("expected Incomplete, got {other:?}"),
    }
    let internal = rs.cursor.state.lock().await;
    assert!(
        !internal.starts.is_pending(start_idx),
        "incomplete outcome must unregister the awaiter"
    );
}

/// A claimed call whose awaiter was dropped without awaiting (the accessor future awaiting
/// the resolution was cancelled) must not wedge the cursor: when the cursor reaches the
/// call's terminal, the drain routes it to the closed receiver (the send fails silently) and
/// drops the registration, leaving no resolver residue behind.
#[test]
async fn dropped_awaiter_terminal_drains_without_residue() {
    // [RecoverySucceeded, Start(2), End(2→3), RemoveRetryPolicy(4)]
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        remove_retry_policy(),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let start_idx = handle.start_idx();
    assert_eq!(start_idx, OplogIndex::from_u64(2));
    drop(handle);

    // A later positional read must drain the abandoned call's End on the way to RemoveRetryPolicy(4).
    let consumed = rs
        .try_get_oplog_entry(|entry| matches!(entry, OplogEntry::RemoveRetryPolicy { .. }))
        .await
        .unwrap();
    assert_eq!(
        consumed.map(|(idx, _)| idx),
        Some(OplogIndex::from_u64(4)),
        "the positional reader must see RemoveRetryPolicy(4), not the abandoned call's End"
    );

    let internal = rs.cursor.state.lock().await;
    assert!(
        !internal.starts.is_pending(start_idx),
        "draining the terminal of a dropped awaiter must drop its registration"
    );
}

/// A scan-ahead (identity-keyed) claim whose awaiter was dropped without awaiting must leave
/// no claimed-ahead residue once the cursor passes the claimed `Start`, and no resolver
/// residue once it passes the terminal — dead registrations from cancelled accessor futures
/// must not accumulate or steal entries from later positional readers.
#[test]
async fn dropped_scan_ahead_claim_leaves_no_residue_once_cursor_passes() {
    fn owned_start_now(parent: u64) -> OplogEntry {
        OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: Some(OplogIndex::from_u64(parent)),
            function_name: HostFunctionName::MonotonicClockNow,
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
                HostRequestNoInput {},
            )))),
            durable_function_type: DurableFunctionType::ReadLocal,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        }
    }

    // [RecoverySucceeded, Start(A=2), Start(B=3, parent=2), End(B=3→4), End(A=2→5)]
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        owned_start_now(2),
        end_for(3, 1),
        end_for(2, 2),
    ])
    .await;

    // The head is Start(A), so the owned claim scan-ahead-claims Start(B) at 3.
    let handle_b = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));
    drop(handle_b);

    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_a.start_idx(), OplogIndex::from_u64(2));

    // Resolving A drives the cursor over the claimed Start(B) (auto-consumed) and End(B)
    // (drained to the dropped receiver) before reaching End(A).
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => {
            assert_eq!(end_idx, OplogIndex::from_u64(5));
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let internal = rs.cursor.state.lock().await;
    assert!(
        !internal.starts.has_claimed_ahead(),
        "passing the claimed Start must remove its claimed-ahead obligation"
    );
    assert!(
        !internal.starts.is_pending(OplogIndex::from_u64(3)),
        "draining the terminal of the dropped scan-ahead claim must drop its registration"
    );
    assert!(
        !internal.starts.is_pending(OplogIndex::from_u64(2)),
        "the resolved call must not stay registered"
    );
}

#[test]
async fn interrupted_call_reports_incomplete_while_sibling_completes() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(B=3→4)] — a worker interrupted mid-call commits A's
    // `Start` but never its terminal, while a concurrent sibling B completed before the
    // interrupt. Replay must resolve B normally and report A as Incomplete (so A can be
    // re-executed live), not error out or misroute B's End to A.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(3, 42),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_a.start_idx(), OplogIndex::from_u64(2));
    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));

    match rs.await_resolution_outcome(handle_a).await.unwrap() {
        ResolutionOutcome::Incomplete => {}
        other => panic!("expected Incomplete for the interrupted call, got {other:?}"),
    }
    match rs.await_resolution_outcome(handle_b).await.unwrap() {
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. }) => {
            assert_eq!(end_idx, OplogIndex::from_u64(4));
        }
        other => panic!("expected Completed for the sibling call, got {other:?}"),
    }
}

#[test]
async fn replay_resolves_cancelled_without_partial() {
    // [RecoverySucceeded, Start, Cancelled { partial: None }] — a call dropped mid-flight live and
    // recorded as `Cancelled` with no partial result replays to a `Cancelled` resolution
    // carrying no payload. (The caller decides how to surface it; the accessor replay path
    // rejects it as an unexpected entry when a response is required.)
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        cancelled_for(2),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Cancelled {
            cancelled_idx,
            partial,
        } => {
            assert_eq!(cancelled_idx, OplogIndex::from_u64(3));
            assert!(partial.is_none());
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
}

#[test]
async fn replay_resolves_cancelled_with_partial_result() {
    // [RecoverySucceeded, Start, Cancelled { partial: Some(..) }] — a call cancelled live with a partial
    // result replays to a `Cancelled` resolution that preserves the recorded partial
    // response payload (the DurableCallSession replay path downloads and converts it).
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        cancelled_with_partial_for(2, 42),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Cancelled {
            cancelled_idx,
            partial,
        } => {
            assert_eq!(cancelled_idx, OplogIndex::from_u64(3));
            match partial {
                Some(response) => match inline_response(response) {
                    HostResponse::MonotonicClockTimestamp(
                        HostResponseMonotonicClockTimestamp { nanos },
                    ) => assert_eq!(nanos, 42),
                    other => panic!("unexpected partial response: {other:?}"),
                },
                other => panic!("expected an inline partial payload, got {other:?}"),
            }
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
}

fn discarded_for(start_index: u64) -> OplogEntry {
    OplogEntry::CompletionDiscarded {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(start_index),
    }
}

fn delivered_for(start_index: u64) -> OplogEntry {
    OplogEntry::CompletionDelivered {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(start_index),
    }
}

fn start_with_parent(parent_start_index: u64) -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: Some(OplogIndex::from_u64(parent_start_index)),
        function_name: HostFunctionName::MonotonicClockNow,
        invocation_id: None,
        observational_owner: None,
        request: Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
            HostRequestNoInput {},
        )))),
        durable_function_type: DurableFunctionType::ReadLocal,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    }
}

fn invocation_finished() -> OplogEntry {
    invocation_finished_for(replayed_invocation_id())
}

fn invocation_finished_for(invocation_id: golem_common::model::InvocationId) -> OplogEntry {
    OplogEntry::AgentInvocationFinished {
        timestamp: Timestamp::now_utc(),
        invocation_id,
        result: golem_common::model::oplog::FinishedResult::Payload(OplogPayload::Inline(
            Box::new(AgentInvocationResult::AgentInitialization.into()),
        )),
        method_name: None,
        consumed_fuel: 0,
        component_revision: ComponentRevision::INITIAL,
        awaits_settlement: false,
        tool_contract: None,
    }
}

#[test]
#[test_r::timeout("30s")]
async fn invocation_local_terminal_survives_the_final_host_call_and_replay_target_changes() {
    let anchor = OplogIndex::from_u64(2);
    let error = AgentError::InternalError("method gave up".into());
    let terminal = OplogIndex::from_u64(5);
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        owned_start_now(2),
        end_for(3, 42),
        OplogEntry::agent_invocation_failed(
            None,
            replayed_invocation_id(),
            error.clone(),
            anchor,
            false,
        ),
        unpinned_invocation_started(),
        invocation_finished(),
    ])
    .await;
    assert_eq!(
        rs.invocation_finish_before(OplogIndex::from_u64(6)),
        Some(anchor),
        "the invocation's own AgentInvocationStarted is a boundary before the cursor reaches it"
    );
    assert_eq!(
        rs.recorded_local_failure_of_invocation(anchor),
        Some(terminal)
    );
    rs.set_replay_target(OplogIndex::from_u64(4)).await.unwrap();
    assert_eq!(rs.recorded_local_failure_of_invocation(anchor), None);
    rs.set_replay_target(OplogIndex::from_u64(7)).await.unwrap();
    assert_eq!(
        rs.recorded_local_failure_of_invocation(anchor),
        Some(terminal)
    );
    assert!(
        rs.recorded_local_failure_of_invocation(OplogIndex::from_u64(6))
            .is_none(),
        "the next invocation's boundary is its own Finished, not a local failure"
    );
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rs.invocation_finish_before(OplogIndex::from_u64(6)),
        Some(terminal)
    );
    let call = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    rs.await_resolution(call).await.unwrap();
    assert!(
        rs.last_replayed_index() < terminal,
        "the host call must not consume the local terminal as a hint"
    );
    assert_eq!(
        rs.get_oplog_entry_agent_method_failure(&replayed_invocation_id(), anchor, &error, None)
            .await
            .unwrap(),
        Some(terminal)
    );
    assert_eq!(rs.last_replayed_index(), terminal);
    assert!(
        rs.get_oplog_entry_agent_invocation_started()
            .await
            .unwrap()
            .is_some()
    );
    assert!(read_invocation_finished(&rs).await.unwrap().is_some());
}

/// The registry of cancel requests no longer holds an ended invocation, so a replayed guest
/// `cancelled` matches either recorded form: the cancelled end, or the failure the live run
/// recorded because no request existed. No other recorded error matches it.
#[test]
fn a_replayed_cancelled_matches_either_recorded_form() {
    let anchor = OplogIndex::from_u64(2);
    let terminal = OplogIndex::from_u64(5);
    let failed = |error| {
        (
            terminal,
            OplogEntry::agent_invocation_failed(
                None,
                replayed_invocation_id(),
                error,
                anchor,
                false,
            ),
        )
    };
    let unrequested = crate::durable_host::invocation::unrequested_cancel_failure();
    for recorded in [AgentError::Cancelled, unrequested.clone()] {
        assert_eq!(
            ReplayState::agent_method_failure(
                failed(recorded),
                anchor,
                &AgentError::Cancelled,
                None
            )
            .unwrap(),
            terminal
        );
    }
    for (recorded, returned) in [
        (
            AgentError::InternalError("other".to_string()),
            AgentError::Cancelled,
        ),
        (AgentError::Cancelled, unrequested.clone()),
        (unrequested, AgentError::InternalError("other".to_string())),
    ] {
        assert!(
            ReplayState::agent_method_failure(failed(recorded), anchor, &returned, None).is_err()
        );
    }
}

#[test]
async fn invocation_local_terminal_rejects_a_different_identity_outcome_anchor_payload_or_parent() {
    let anchor = OplogIndex::from_u64(2);
    let error = AgentError::InternalError("method gave up".into());
    for entry in [
        invocation_finished(),
        OplogEntry::agent_invocation_failed(
            None,
            golem_common::model::InvocationId(uuid::Uuid::from_u128(99)),
            error.clone(),
            anchor,
            false,
        ),
        OplogEntry::agent_invocation_failed(
            Some(OplogIndex::INITIAL),
            replayed_invocation_id(),
            error.clone(),
            anchor,
            false,
        ),
        OplogEntry::agent_invocation_failed(
            None,
            replayed_invocation_id(),
            error.clone(),
            anchor.next(),
            false,
        ),
        OplogEntry::agent_invocation_failed(
            None,
            replayed_invocation_id(),
            AgentError::InternalError("other".into()),
            anchor,
            false,
        ),
    ] {
        let rs = replay_state_over(vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            entry,
        ])
        .await;
        rs.get_oplog_entry_agent_invocation_started()
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            rs.get_oplog_entry_agent_method_failure(
                &replayed_invocation_id(),
                anchor,
                &error,
                None
            )
            .await,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ));
    }
    for success in [false, true] {
        let rs = replay_state_over(vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            OplogEntry::agent_invocation_failed(
                None,
                replayed_invocation_id(),
                error.clone(),
                anchor,
                false,
            ),
        ])
        .await;
        rs.get_oplog_entry_agent_invocation_started()
            .await
            .unwrap()
            .unwrap();
        let result = if success {
            rs.get_oplog_entry_agent_invocation_finished(&replayed_invocation_id())
                .await
                .map(|_| ())
        } else {
            rs.get_oplog_entry_agent_invocation_started()
                .await
                .map(|_| ())
        };
        assert!(matches!(
            result,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ));
    }
}

#[test]
async fn invocation_local_terminal_is_optional_only_at_the_natural_tail() {
    let anchor = OplogIndex::from_u64(2);
    let error = AgentError::InternalError("method gave up".into());
    for later_history in [false, true] {
        let mut entries = vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
        ];
        if later_history {
            entries.push(unpinned_invocation_started());
        }
        let rs = replay_state_over(entries).await;
        rs.get_oplog_entry_agent_invocation_started()
            .await
            .unwrap()
            .unwrap();
        let result = rs
            .get_oplog_entry_agent_method_failure(&replayed_invocation_id(), anchor, &error, None)
            .await;
        if later_history {
            assert!(matches!(
                result,
                Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
            ));
        } else {
            assert!(result.unwrap().is_none());
        }
    }
}

async fn read_invocation_finished(
    rs: &ReplayState,
) -> Result<Option<AgentInvocationResult>, WorkerExecutorError> {
    rs.get_oplog_entry_agent_invocation_finished(&replayed_invocation_id())
        .await
        .map(|finished| finished.map(|terminal| terminal.result))
}

#[test]
async fn invocation_result_replay_keeps_the_return_reference_without_reading_the_entry_again() {
    let oplog = Arc::new(InMemoryOplog::new());
    let output = 73u32.into_typed_schema_value().unwrap();
    let value = encode_recursive_stream_value(output.value(), |_, _| unreachable!())
        .unwrap()
        .encode_to_vec();
    let returned = OplogIndex::from_u64(3);
    let finished = OplogIndex::from_u64(4);
    let terminal = OplogEntry::agent_invocation_finished(
        replayed_invocation_id(),
        FinishedResult::Returned(returned),
        None,
        0,
        ComponentRevision::INITIAL,
        false,
        None,
    );
    *oplog.entries.lock().unwrap() = vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        OplogEntry::agent_invocation_returned(
            replayed_invocation_id(),
            OplogPayload::Inline(Box::new(ReturnedValue {
                value,
                stream_bindings: vec![],
            })),
            None,
            ComponentRevision::INITIAL,
        ),
        terminal.clone(),
    ];
    let replay = test_replay_state(test_agent_id(), oplog.clone(), DeletedRegions::new(), None)
        .await
        .unwrap();
    oplog.reads.lock().unwrap().clear();

    let result = replay
        .agent_invocation_finished((finished, terminal))
        .await
        .unwrap();

    assert_eq!(result.finished_index, finished);
    assert_eq!(result.returned_index, Some(returned));
    assert_eq!(
        result.result,
        AgentInvocationResult::AgentMethod {
            output: output.into_parts().1
        }
    );
    assert!(oplog.reads.lock().unwrap().is_empty());
}

#[test]
async fn invocation_result_replay_rejects_a_reference_to_another_invocation_or_kind() {
    for wrong_kind in [false, true] {
        let source = if wrong_kind {
            OplogEntry::suspend()
        } else {
            OplogEntry::agent_invocation_returned(
                uuid::Uuid::from_u128(999).into(),
                OplogPayload::Inline(Box::new(ReturnedValue {
                    value: vec![],
                    stream_bindings: vec![],
                })),
                None,
                ComponentRevision::INITIAL,
            )
        };
        let terminal = OplogEntry::agent_invocation_finished(
            replayed_invocation_id(),
            FinishedResult::Returned(OplogIndex::from_u64(3)),
            None,
            0,
            ComponentRevision::INITIAL,
            false,
            None,
        );
        let rs = replay_state_over(vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            source,
            terminal.clone(),
        ])
        .await;
        let error = rs
            .agent_invocation_finished((OplogIndex::from_u64(4), terminal))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(if wrong_kind {
                "not AgentInvocationReturned"
            } else {
                "another invocation"
            }),
            "{error}"
        );
    }
}

fn test_invocation_wallet_pin() -> InvocationWalletPin {
    InvocationWalletPin {
        wallet_token: WalletVersionToken {
            wallet_id_hash: [5; 32],
            generation: 1,
        },
        pinned_card_ids: Vec::new(),
        scope_card_id: None,
    }
}

fn invocation_error_for(
    invocation_id: golem_common::model::InvocationId,
    retry_from: u64,
) -> OplogEntry {
    OplogEntry::error(
        None,
        OplogErrorKind::Invocation,
        Some(invocation_id),
        AgentError::TransientError("boom".to_string()),
        OplogIndex::from_u64(retry_from),
        None,
        None,
        None,
    )
}

#[test]
async fn replayed_finished_naming_another_invocation_is_rejected() {
    // [RecoverySucceeded, AgentInvocationFinished(other)] — the recorded terminal is in the
    // position of the replayed invocation's terminal, but it names another invocation.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        invocation_finished_for(uuid::Uuid::from_u128(2).into()),
    ])
    .await;

    let result = read_invocation_finished(&rs).await;
    assert!(
        matches!(
            result,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ),
        "expected an unexpected-oplog-entry error, got {result:?}"
    );
}

#[test]
async fn replayed_finished_naming_the_replayed_invocation_is_accepted() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        invocation_finished(),
    ])
    .await;

    let terminal = rs
        .get_oplog_entry_agent_invocation_finished(&replayed_invocation_id())
        .await
        .unwrap()
        .expect("expected the matching invocation terminal");
    assert_eq!(terminal.finished_index, OplogIndex::from_u64(2));
    assert_eq!(terminal.returned_index, None);
    assert!(matches!(
        terminal.result,
        AgentInvocationResult::AgentInitialization
    ));
}

async fn replay_invocation_with_error(
    error_invocation_id: golem_common::model::InvocationId,
) -> Result<(), WorkerExecutorError> {
    // [RemoveRetryPolicy, AgentInvocationStarted, Start, Error(retry_from: Start), End,
    //  AgentInvocationFinished]
    let rs = replay_state_over(vec![
        remove_retry_policy(),
        invocation_started(test_invocation_wallet_pin()),
        owned_start_now(2),
        invocation_error_for(error_invocation_id, 3),
        end_for(3, 42),
        invocation_finished(),
    ])
    .await;
    rs.get_oplog_entry_agent_invocation_started()
        .await?
        .expect("expected invocation start");
    let handle = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await?;
    rs.await_resolution(handle).await?;
    read_invocation_finished(&rs).await?;
    Ok(())
}

#[test]
async fn replayed_invocation_error_naming_a_finished_invocation_is_accepted() {
    // A background task that outlives its invocation records retry errors that name the earlier,
    // already finished invocation. An `Error` is a hint, so it never makes replay diverge.
    replay_invocation_with_error(uuid::Uuid::from_u128(3).into())
        .await
        .expect("an error naming a finished invocation must replay");
}

#[test]
async fn replayed_invocation_error_naming_the_replayed_invocation_is_accepted() {
    replay_invocation_with_error(replayed_invocation_id())
        .await
        .expect("an error of the replayed invocation must replay");
}

#[test]
async fn invocation_boundary_tolerates_abandoned_closed_start() {
    // [RecoverySucceeded, Start(2), End(2→3), AgentInvocationFinished(4)] — the durable call was issued
    // live but the replayed guest never re-issued it (an abandoned branch). At the invocation
    // boundary the never-claimed Start and its End are drained instead of failing the
    // positional read.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        invocation_finished(),
    ])
    .await;
    let result = read_invocation_finished(&rs).await.unwrap();
    assert!(matches!(
        result,
        Some(AgentInvocationResult::AgentInitialization)
    ));
}

#[test]
async fn invocation_boundary_rejects_abandoned_delivered_completion() {
    // A CompletionDelivered marker proves the recorded guest received the call's result. If replay
    // reaches the invocation boundary without claiming that Start, this is divergence rather than
    // a tolerable live-only abandoned branch and must fail instead of parking forever at the marker.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        delivered_for(2),
        invocation_finished(),
    ])
    .await;

    let error = read_invocation_finished(&rs)
        .await
        .expect_err("an unclaimed delivered completion must be fatal");
    assert!(
        error.to_string().contains("recorded guest received"),
        "unexpected error: {error}"
    );
}

#[test]
async fn invocation_boundary_tolerates_abandoned_cancelled_start() {
    // Same as above but the abandoned call was closed by a `Cancelled` terminal.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        cancelled_for(2),
        invocation_finished(),
    ])
    .await;
    let result = read_invocation_finished(&rs).await.unwrap();
    assert!(matches!(
        result,
        Some(AgentInvocationResult::AgentInitialization)
    ));
}

#[test]
async fn invocation_boundary_tolerates_nested_abandoned_scope() {
    // [RecoverySucceeded, Start(2), Start(3, parent=2), End(3→4), End(2→5), AgentInvocationFinished(6)] —
    // an abandoned scope root with an abandoned child, both properly closed, is tolerated as
    // a structurally valid closed tail.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        end_for(3, 43),
        end_for(2, 42),
        invocation_finished(),
    ])
    .await;
    let result = read_invocation_finished(&rs).await.unwrap();
    assert!(matches!(
        result,
        Some(AgentInvocationResult::AgentInitialization)
    ));
}

#[test]
async fn invocation_boundary_rejects_unclosed_abandoned_start() {
    // [RecoverySucceeded, AgentInvocationStarted(2), Start(3), AgentInvocationFinished(4)] — a
    // dangling abandoned Start of the invocation with no terminal before the finished marker
    // stays fatal: the closed-tail structural validation fails.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        anchored_start(2, 0),
        invocation_finished(),
    ])
    .await;
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("an invocation starts");
    let err = read_invocation_finished(&rs)
        .await
        .expect_err("unclosed abandoned Start must be fatal");
    assert!(
        err.to_string().contains("unclosed abandoned Start"),
        "unexpected error: {err}"
    );
}

#[test]
async fn invocation_boundary_rejects_duplicate_terminal() {
    // [RecoverySucceeded, Start(2), End(2→3), End(2→4), AgentInvocationFinished(5)] — a second terminal
    // closing the same abandoned Start is corruption, not tolerated noise.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        end_for(2, 43),
        invocation_finished(),
    ])
    .await;
    let err = read_invocation_finished(&rs)
        .await
        .expect_err("duplicate terminal for an abandoned Start must be fatal");
    assert!(
        err.to_string().contains("already closed"),
        "unexpected error: {err}"
    );
}

#[test]
async fn invocation_boundary_rejects_terminal_without_start() {
    // [RecoverySucceeded, End(7→2), AgentInvocationFinished(3)] — a terminal whose Start was never drained
    // as abandoned (and is not awaited/orphaned) is not tolerated; the positional read still
    // fails with the unexpected entry.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        end_for(7, 42),
        invocation_finished(),
    ])
    .await;
    let err = read_invocation_finished(&rs)
        .await
        .expect_err("terminal without a matching abandoned Start must be fatal");
    let divergence = divergence_of(&err);
    assert_eq!(divergence.oplog_index, OplogIndex::from_u64(2), "{err}");
    assert!(divergence.expected.to_string().starts_with("End"), "{err}");
    assert_eq!(divergence.actual, ReplayStep::invocation_end(), "{err}");
}

#[test]
async fn invocation_boundary_rejects_unrelated_entry() {
    // [RecoverySucceeded, RemoveRetryPolicy(2), AgentInvocationFinished(3)] — non-hint entries other than abandoned
    // durable-call records stay fatal on the walk to the finished marker (`RemoveRetryPolicy` is not a
    // hint entry).
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        remove_retry_policy(),
        invocation_finished(),
    ])
    .await;
    let err = read_invocation_finished(&rs)
        .await
        .expect_err("unrelated positional entry must be fatal");
    let divergence = divergence_of(&err);
    assert_eq!(divergence.oplog_index, OplogIndex::from_u64(2), "{err}");
    assert!(
        divergence
            .expected
            .to_string()
            .starts_with("RemoveRetryPolicy"),
        "the recorded entry is the expected step: {err}"
    );
    assert_eq!(divergence.actual, ReplayStep::invocation_end(), "{err}");
}

#[test]
async fn invocation_boundary_does_not_drain_claimed_start() {
    // [RecoverySucceeded, Start(2), End(2→3), AgentInvocationFinished(4)] with the Start claimed by a
    // concurrent replay call: the claim consumes the Start, the boundary walk drains the End
    // to the claim's resolver (awaited terminal), and the finished marker is read cleanly.
    // The claimed call still resolves as Completed — it is never miscounted as abandoned.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        invocation_finished(),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    let result = read_invocation_finished(&rs).await.unwrap();
    assert!(matches!(
        result,
        Some(AgentInvocationResult::AgentInitialization)
    ));

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed { end_idx, .. } => {
            assert_eq!(end_idx, OplogIndex::from_u64(3));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn invocation_boundary_tolerates_abandoned_child_of_claimed_start() {
    // [RecoverySucceeded, Start(2), Start(3, parent=2), End(3→4), CompletionDiscarded(3),
    // End(2→6), AgentInvocationFinished(7)] with Start(2) claimed — the exact shape a
    // discarded response-body chunk leaves behind: the parent consume-body scope is claimed
    // by the replayed guest, but the guest dropped the body reader before the persisted
    // child chunk was delivered (the child's marker records the discard) and never demands
    // it again on replay. The boundary walk drains the abandoned child records, skips the
    // hint marker, routes the parent's awaited End to its claim, and reads the finished
    // marker cleanly.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        end_for(3, 43),
        discarded_for(3),
        end_for(2, 42),
        invocation_finished(),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle.start_idx(), OplogIndex::from_u64(2));

    let result = read_invocation_finished(&rs).await.unwrap();
    assert!(matches!(
        result,
        Some(AgentInvocationResult::AgentInitialization)
    ));

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed { end_idx, .. } => {
            assert_eq!(end_idx, OplogIndex::from_u64(6));
        }
        other => panic!("expected Completed for the claimed parent, got {other:?}"),
    }
}

#[test]
async fn invocation_boundary_rejects_abandoned_start_with_unknown_parent() {
    // [RecoverySucceeded, Start(2, parent=99), End(2→3), AgentInvocationFinished(4)] — no
    // producer records a parent the walked records do not hold: a jump or a revert deletes a
    // suffix of the oplog, so no later record references a deleted Start. The orphaned parent of
    // the abandoned Start is a divergence.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_with_parent(99),
        end_for(2, 42),
        invocation_finished(),
    ])
    .await;
    let err = read_invocation_finished(&rs)
        .await
        .expect_err("an abandoned Start with an unknown parent must be fatal");
    assert!(
        err.to_string().contains("references the later entry 99"),
        "unexpected error: {err}"
    );
}

#[test]
async fn invocation_boundary_rejects_cancelled_after_end() {
    // [RecoverySucceeded, Start(2), End(2→3), Cancelled(2→4), AgentInvocationFinished(5)] — a mixed
    // duplicate terminal (a `Cancelled` closing an abandoned Start already closed by an
    // `End`) is corruption, not tolerated noise.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        cancelled_for(2),
        invocation_finished(),
    ])
    .await;
    let err = read_invocation_finished(&rs)
        .await
        .expect_err("a Cancelled closing an already-Ended abandoned Start must be fatal");
    assert!(
        err.to_string().contains("already closed"),
        "unexpected error: {err}"
    );
}

#[test]
async fn invocation_boundary_rejects_terminal_of_resolved_claimed_start() {
    // [RecoverySucceeded, Start(2), End(2→3), End(2→4), AgentInvocationFinished(5)] with Start(2)
    // claimed and resolved before the boundary read: the first End resolves the claim, so
    // the second End targets a start that is neither awaited nor drained as abandoned — it
    // stays fatal on the walk to the finished marker instead of being normalized into the
    // abandoned tail.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        end_for(2, 43),
        invocation_finished(),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed { end_idx, .. } => {
            assert_eq!(end_idx, OplogIndex::from_u64(3));
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let err = read_invocation_finished(&rs)
        .await
        .expect_err("a duplicate terminal of a resolved claimed Start must be fatal");
    let divergence = divergence_of(&err);
    assert!(divergence.expected.to_string().starts_with("End"), "{err}");
    assert_eq!(divergence.actual, ReplayStep::invocation_end(), "{err}");
}

#[test]
async fn invocation_boundary_rejects_unclaimed_fork_pair() {
    // [RecoverySucceeded, AgentInvocationStarted(2), Start(3, GolemApiFork), End(3→4, Forked),
    // AgentInvocationFinished(5)] — an unclaimed fork pair is a dedicated-positional-consumer
    // record that the replayed guest never requested. It must stay fatal at the invocation
    // boundary, and no replay event may be applied for it.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        with_invocation_id(fork_start(), 2, 0),
        OplogEntry::End {
            timestamp: Timestamp::now_utc(),
            start_index: OplogIndex::from_u64(3),
            response: Some(OplogPayload::Inline(Box::new(HostResponse::GolemApiFork(
                HostResponseGolemApiFork {
                    forked_agent_id: Some(AgentId::from_parts(7, 1)),
                    result: Ok(ForkResult::Forked),
                },
            )))),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: None,
        },
        invocation_finished(),
    ])
    .await;
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("an invocation starts");
    // The invocation's wallet pin is the only event before the fork pair.
    rs.take_new_replay_events();

    let err = read_invocation_finished(&rs)
        .await
        .expect_err("an unclaimed GolemApiFork pair must stay fatal");
    assert!(
        err.to_string().contains("GolemApiFork"),
        "unexpected error: {err}"
    );

    assert!(
        rs.take_new_replay_events().is_empty(),
        "no replay event may be emitted for the rejected fork pair"
    );
}

/// The target of a fork that an entity body called: the copied prefix, which ends at the body's
/// entity `Start` (3) under the invocation started at 2, then the fork call pair that
/// `write_guest_result` copies with `owner`.
async fn entity_fork_target(owner: ForkCallOwner) -> (ReplayState, Arc<InMemoryOplog>) {
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        with_parent(start_named(HostFunctionName::GolemEntityInvoke), 2),
    ] {
        oplog.add(entry).await.unwrap();
    }
    write_guest_result(oplog.as_ref(), owner, &AgentId::from_parts(7, 1))
        .await
        .unwrap();
    let rs = test_replay_state(
        test_agent_id(),
        oplog.clone() as Arc<dyn Oplog>,
        DeletedRegions::default(),
        None,
    )
    .await
    .unwrap();
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("an invocation starts");
    let body = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::GolemEntityInvoke,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    assert_eq!(body.start_idx(), OplogIndex::from_u64(3));
    (rs, oplog)
}

/// The fork call of the entity body at 3, as the body replays it.
fn entity_fork_claim(fork_id: DurableInvocationId) -> StartClaim {
    StartClaim::owned(
        &HostFunctionName::GolemApiFork,
        &DurableFunctionType::WriteRemote,
        OplogIndex::from_u64(3),
    )
    .with_invocation_id(Some(fork_id))
}

#[test]
async fn a_fork_copy_repeats_the_entity_parent_its_target_replay_claims() {
    let fork_id = DurableInvocationId::new(OplogIndex::from_u64(3), 0);
    let (rs, oplog) = entity_fork_target(ForkCallOwner {
        parent_start_index: Some(OplogIndex::from_u64(3)),
        invocation_id: Some(fork_id),
        ..ForkCallOwner::default()
    })
    .await;
    assert!(matches!(
        oplog.read(TEST_READ, OplogIndex::from_u64(4)).await.unwrap(),
        OplogEntry::Start {
            function_name: HostFunctionName::GolemApiFork,
            parent_start_index: Some(parent),
            invocation_id: Some(id),
            ..
        } if parent == OplogIndex::from_u64(3) && id == fork_id
    ));

    let ReplayStartClaimOutcome::Claimed { handle, .. } = rs
        .claim_start_or_replay_end(entity_fork_claim(fork_id))
        .await
        .unwrap()
    else {
        panic!("the entity body claims the copied fork call");
    };
    assert!(matches!(
        rs.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(5)
    ));
}

#[test]
async fn a_fork_copy_without_the_entity_parent_is_not_claimed_by_the_body() {
    let fork_id = DurableInvocationId::new(OplogIndex::from_u64(3), 0);
    let (rs, _) = entity_fork_target(ForkCallOwner {
        invocation_id: Some(fork_id),
        ..ForkCallOwner::default()
    })
    .await;
    let outcome = rs
        .claim_start_or_replay_end(entity_fork_claim(fork_id))
        .await;
    assert!(
        !matches!(outcome, Ok(ReplayStartClaimOutcome::Claimed { .. })),
        "a copy without the parent does not match the body's claim: {:?}",
        outcome.err()
    );
}

#[test]
async fn invocation_boundary_tolerates_abandoned_consume_body_scope_shape() {
    // The actual shape a fully abandoned P3 consume-body leaves behind:
    //
    //   [RecoverySucceeded,
    //    Start(2, P3HttpClientConsumeBody, WriteRemote),                         — parent scope
    //    Start(3, P3HttpClientConsumeBodyChunk, WriteRemote,
    //          parent_start_index=2),                                          — child chunk
    //    End(3→4, Data),                                                       — persisted chunk
    //    CompletionDiscarded(3),                                               — never delivered
    //    End(2→6, Trailers(None)),                                             — scope closed
    //    AgentInvocationFinished(7)]
    //
    // The replayed guest never re-issued the consume-body call, so nothing claims the
    // parent: the boundary walk drains the whole abandoned subtree (parent scope,
    // discarded child, both terminals), skips the discard hint, and reads the finished
    // marker cleanly.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::P3HttpClientConsumeBody,
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
                HostRequestNoInput {},
            )))),
            durable_function_type: DurableFunctionType::WriteRemote,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        },
        OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: Some(OplogIndex::from_u64(2)),
            function_name: HostFunctionName::P3HttpClientConsumeBodyChunk,
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
                HostRequestNoInput {},
            )))),
            durable_function_type: DurableFunctionType::WriteRemote,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        },
        OplogEntry::End {
            timestamp: Timestamp::now_utc(),
            start_index: OplogIndex::from_u64(3),
            response: Some(OplogPayload::Inline(Box::new(
                HostResponse::P3HttpClientConsumeBodyChunk(
                    HostResponseP3HttpClientConsumeBodyChunk {
                        chunk: SerializableP3HttpBodyChunk::Data(vec![1, 2, 3]),
                    },
                ),
            ))),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: None,
        },
        discarded_for(3),
        OplogEntry::End {
            timestamp: Timestamp::now_utc(),
            start_index: OplogIndex::from_u64(2),
            response: Some(OplogPayload::Inline(Box::new(
                HostResponse::P3HttpClientConsumeBodyResult(
                    HostResponseP3HttpClientConsumeBodyResult {
                        result: SerializableP3HttpConsumeBodyResult::Trailers(None),
                    },
                ),
            ))),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: None,
        },
        invocation_finished(),
    ])
    .await;

    let result = read_invocation_finished(&rs).await.unwrap();
    assert!(matches!(
        result,
        Some(AgentInvocationResult::AgentInitialization)
    ));
    // Reaching the end of replay emits `ReplayFinished`; the drained subtree itself must not
    // emit any side-effecting event (`ForkReplayed` / `UpdateReplayed`).
    let events = rs.take_new_replay_events();
    assert!(
        events
            .iter()
            .all(|event| matches!(event, ReplayEvent::ReplayFinished)),
        "draining the abandoned consume-body subtree must not emit side-effecting replay \
             events, got {events:?}"
    );
}

#[test]
async fn replay_resolves_completed_but_discarded() {
    // [RecoverySucceeded, Start, End, CompletionDiscarded] — the End was persisted live but its response
    // was never delivered to the guest (the marker records the discard), so replay must
    // resolve the call as CompletedButDiscarded, carrying the recorded response so deferred
    // replay can perform the recorded post-`End` continuation before parking.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        discarded_for(2),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::CompletedButDiscarded {
            end_idx,
            marker_idx,
            response,
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(3));
            assert_eq!(marker_idx, OplogIndex::from_u64(4));
            assert!(response.is_some());
        }
        other => panic!("expected CompletedButDiscarded, got {other:?}"),
    }
}

#[test]
async fn marked_completion_is_prefetched_without_advancing_past_intervening_entry() {
    // The call completed only after another durable operation was recorded. Replay must expose the
    // host result without consuming that intervening operation, otherwise a guest scheduler that
    // waits for the call's readiness before reproducing the operation deadlocks. Guest delivery is
    // still held at the marker after both the intervening entry and the End are consumed.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        remove_retry_policy(),
        end_for(2, 42),
        delivered_for(2),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed {
            end_idx,
            delivery_marker,
            ..
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(4));
            assert_eq!(delivery_marker, Some(OplogIndex::from_u64(5)));
        }
        other => panic!("expected marked completion, got {other:?}"),
    }
    assert_eq!(
        rs.last_replayed_index(),
        OplogIndex::from_u64(2),
        "prefetching the End must not advance the positional cursor"
    );

    let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(3));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));

    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(5), None)
        .await
        .unwrap();
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));
    barrier.acknowledge();
}

#[test]
#[test_r::timeout("10s")]
async fn unregister_after_scan_ahead_prefetch_keeps_exact_terminal_drainage() {
    // B's terminal is ready while both its Start and A's intervening operation remain unread.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        remove_retry_policy(),
        end_for(3, 73),
        delivered_for(3),
        end_for(2, 41),
    ])
    .await;
    let b = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    let (
        start,
        crate::durable_host::concurrent::ReplayCallResolution::Cursor {
            mut receiver,
            historical_reconstruction: reconstruction,
            ..
        },
    ) = b.into_parts()
    else {
        panic!("an unretained claim owns its cursor receiver");
    };
    assert_eq!(start, OplogIndex::from_u64(3));
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(1));
    assert!(matches!(
        receiver.try_recv().unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, delivery_marker, .. })
            if end_idx == OplogIndex::from_u64(5)
                && delivery_marker == Some(OplogIndex::from_u64(6))
    ));
    rs.cursor.state.lock().await.starts.unregister(start);
    drop(reconstruction);
    {
        let state = rs.cursor.state.lock().await;
        assert!(state.starts.is_claimed_ahead(&start));
        assert!(state.starts.owns_terminal(start, OplogIndex::from_u64(5)));
        assert!(!state.starts.owns_terminal(start, OplogIndex::from_u64(7)));
    }
    let a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(a.start_idx(), OplogIndex::from_u64(2));
    let (index, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(index, OplogIndex::from_u64(4));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
    let barrier = rs
        .await_completion_delivery(start, OplogIndex::from_u64(6), None)
        .await
        .unwrap();
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(6));
    barrier.acknowledge();
    assert!(matches!(
        rs.await_resolution_outcome(a).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(7)
    ));
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(7));
    assert!(matches!(
        receiver.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));
    assert!(!rs.has_unclaimed_retained_starts());
    let state = rs.cursor.state.lock().await;
    assert!(!state.starts.has_claimed_ahead());
    assert!(!state.starts.has_claim(start));
}

#[test]
#[test_r::timeout("10s")]
async fn regrowth_preserves_registered_and_unregistered_ahead_claims() {
    for unregister in [false, true] {
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_now(),
            start_with_parent(2),
            start_with_parent(2),
        ])
        .await;
        let parent = OplogIndex::from_u64(2);
        let claim = || {
            rs.claim_owned_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
                parent,
            )
        };
        let first = claim().await.unwrap();
        assert_eq!(first.start_idx(), OplogIndex::from_u64(3));
        if unregister {
            rs.cursor
                .state
                .lock()
                .await
                .starts
                .unregister(first.start_idx());
        }
        rs.set_replay_target(parent).await.unwrap();
        rs.set_replay_target(OplogIndex::from_u64(4)).await.unwrap();
        assert_eq!(claim().await.unwrap().start_idx(), OplogIndex::from_u64(4));
    }
}

#[test]
#[test_r::timeout("10s")]
async fn unregister_waiting_scan_ahead_claim_drains_start_but_not_terminal() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        end_for(3, 73),
        end_for(2, 41),
    ])
    .await;
    let b = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    let (
        start,
        crate::durable_host::concurrent::ReplayCallResolution::Cursor {
            mut receiver,
            historical_reconstruction: reconstruction,
            ..
        },
    ) = b.into_parts()
    else {
        panic!("an unretained claim owns its cursor receiver");
    };
    assert_eq!(start, OplogIndex::from_u64(3));
    rs.cursor.state.lock().await.starts.unregister(start);
    drop(reconstruction);
    assert!(matches!(
        receiver.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));
    let a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(a.start_idx(), OplogIndex::from_u64(2));
    let (index, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(index, OplogIndex::from_u64(4));
    assert!(matches!(entry, OplogEntry::End { start_index, .. } if start_index == start));
    assert!(!rs.has_unclaimed_retained_starts());
    assert!(matches!(
        rs.await_resolution_outcome(a).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(5)
    ));
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));
    assert!(!rs.cursor.state.lock().await.starts.has_claimed_ahead());
}

#[test]
#[test_r::timeout("10s")]
async fn missing_marked_end_preserves_committed_claim_effects() {
    for path in ["head", "ahead", "retained"] {
        let retained = path == "retained";
        let start_index = OplogIndex::from_u64(if path == "head" { 2 } else { 3 });
        let card = stored_test_card(CardId::new());
        let mut entries = vec![OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        }];
        if path != "head" {
            entries.push(start_now());
            entries.push(start_with_parent(2));
        } else {
            entries.push(start_now());
        }
        if retained {
            entries.push(OplogEntry::CardDerived {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                card: Box::new(card.clone()),
                wallet_generation: 0,
                transfer_id: None,
            });
        }
        let positional_index = OplogIndex::from_u64(entries.len() as u64 + 1);
        entries.push(remove_retry_policy());
        entries.push(delivered_for(start_index.into()));
        entries.push(end_for(start_index.into(), 73));
        if path != "head" {
            entries.push(end_for(2, 41));
        }
        let rs = replay_state_over(entries).await;
        let mut owner = if retained {
            let owner = rs
                .claim_concurrent_start(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .await
                .unwrap();
            assert_eq!(owner.start_idx(), OplogIndex::from_u64(2));
            rs.drain_awaited_terminals().await.unwrap();
            assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(4));
            assert_eq!(rs.last_replayed_non_hint_index(), OplogIndex::from_u64(2));
            assert!(rs.has_unclaimed_retained_starts());
            assert_eq!(rs.pending_card_derivation(card.card_id()).await, None);
            assert!(rs.take_new_replay_events().is_empty());
            Some(owner)
        } else {
            None
        };

        // The indexed End is after its marker. Only registration validates that ordering.
        let result = if path == "head" {
            rs.claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
        } else {
            rs.claim_owned_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
                OplogIndex::from_u64(2),
            )
            .await
        };
        let error = result.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("without a matching End before the marker"),
            "{path}: {error}"
        );
        {
            let state = rs.cursor.state.lock().await;
            assert!(!state.starts.is_pending(start_index), "{path}");
            assert!(!state.starts.has_claim(start_index), "{path}");
            assert_eq!(
                state.starts.is_claimed_ahead(&start_index),
                path == "ahead",
                "{path}"
            );
        }
        assert!(!rs.has_unclaimed_retained_starts(), "{path}");
        assert_eq!(
            rs.last_replayed_index(),
            OplogIndex::from_u64(match path {
                "head" => 2,
                "ahead" => 1,
                "retained" => 4,
                _ => unreachable!(),
            }),
            "{path}"
        );
        assert_eq!(
            rs.last_replayed_non_hint_index(),
            if path == "ahead" {
                OplogIndex::NONE
            } else {
                start_index
            },
            "{path}"
        );
        if retained {
            assert_eq!(
                rs.pending_card_derivation(card.card_id()).await,
                Some((card.clone(), 0)),
            );
            assert_eq!(
                rs.take_new_replay_events(),
                vec![ReplayEvent::CardDerived {
                    card,
                    wallet_generation: 0
                }],
            );
        }
        if path == "ahead" {
            let claimed = rs
                .claim_concurrent_start(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .await
                .unwrap();
            assert_eq!(claimed.start_idx(), OplogIndex::from_u64(2));
            owner = Some(claimed);
        }
        // Head and retained Starts were already consumed. The failed ahead claim must still
        // drain its Start rather than retaining it for a second caller.
        let (index, entry) = rs.get_oplog_entry(None).await.unwrap();
        assert_eq!(index, positional_index, "{path}");
        assert!(
            matches!(entry, OplogEntry::RemoveRetryPolicy { .. }),
            "{path}"
        );
        assert!(!rs.has_unclaimed_retained_starts(), "{path}");
        assert!(
            !rs.cursor.state.lock().await.starts.has_claimed_ahead(),
            "{path}"
        );
        drop(owner);
    }
}

#[test]
#[test_r::timeout("10s")]
async fn host_internal_end_does_not_wait_for_accessor_continuation() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 41),
        start_now(),
        end_for(4, 73),
        remove_retry_policy(),
    ])
    .await;
    let internal = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let (resolved, resolution_ready) = tokio::sync::oneshot::channel();
    let continuation = rs.run_owned_cursor_op(move |state| async move {
        let result = state.await_resolution_outcome(internal).await;
        resolved.send(()).unwrap();
        result
    });
    tokio::pin!(continuation);
    let continuation_result = futures::poll!(continuation.as_mut());
    resolution_ready.await.unwrap();

    // Model a direct host call holding the Store. The accessor continuation remains unpolled
    // until this reader finishes; nothing may require that continuation to acknowledge End.
    let direct = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert!(matches!(
        rs.await_resolution(direct).await.unwrap(),
        Resolution::Completed { end_idx, delivery_marker: None, .. }
            if end_idx == OplogIndex::from_u64(5)
    ));
    let continuation_result = match continuation_result {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => continuation.await,
    };
    assert!(matches!(
        continuation_result.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed {
            end_idx, delivery_marker: None, ..
        }) if end_idx == OplogIndex::from_u64(3)
    ));
}

#[test]
async fn replay_delivery_marker_holds_cursor_until_guest_boundary() {
    // A completed before B was started, but A's callback was handed to the guest only after B
    // completed. Replay returns A's response to its host-side continuation at End, lets B advance,
    // then positionally consumes A's delivery marker. Once consumed, no later entry can advance
    // until A's actual guest-facing boundary acknowledges the transferred cursor gate.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        start_now(),
        end_for(4, 43),
        delivered_for(2),
        remove_retry_policy(),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed {
            end_idx,
            delivery_marker,
            ..
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(3));
            assert_eq!(delivery_marker, Some(OplogIndex::from_u64(6)));
        }
        other => panic!("expected A to complete for host-side continuation, got {other:?}"),
    }
    // A's awaiter drained past B's still-unclaimed Start (retained for B's owner together with
    // its End) and parked at A's delivery marker.
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));
    assert!(rs.has_unclaimed_retained_starts());

    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(5)),
        other => panic!("expected B to complete, got {other:?}"),
    }
    let next = rs.get_oplog_entry(None);
    tokio::pin!(next);
    assert!(
        futures::poll!(next.as_mut()).is_pending(),
        "an unrelated positional reader must not steal A's delivery marker"
    );
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));

    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(6), None)
        .await
        .unwrap();
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(6));
    assert_eq!(
        rs.last_replayed_non_hint_index(),
        OplogIndex::from_u64(5),
        "the delivery scheduling barrier remains a hint"
    );

    assert!(
        futures::poll!(next.as_mut()).is_pending(),
        "later cursor work must wait until the recorded guest boundary"
    );
    barrier.acknowledge();
    let (idx, _) = next.await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(7));
}

fn consumer_observation(reader_slot: u32, guest: bool, terminal: bool) -> OplogEntry {
    consumer_observation_with_parent(reader_slot, guest, terminal, None)
}

/// A guest consumer observation whose read was performed by the scope rooted at `parent`,
/// such as a tool body reading its durable stdin.
fn guest_consumer_observation_of(reader_slot: u32, parent: u64) -> OplogEntry {
    consumer_observation_with_parent(reader_slot, true, false, Some(OplogIndex::from_u64(parent)))
}

fn consumer_observation_with_parent(
    reader_slot: u32,
    guest: bool,
    terminal: bool,
    parent_start_index: Option<OplogIndex>,
) -> OplogEntry {
    use golem_common::model::durable_stream::{
        LocalStreamReaderId, STREAM_CONSUMER_RECORD_FORMAT_VERSION, StreamConsumerItemValueRecord,
        StreamConsumerObservation, StreamConsumerTerminalRecord, StreamOffset,
        StreamRegistrationInvocation, StreamSessionRecord, StreamTerminal,
    };
    let observation = if guest {
        StreamConsumerObservation::Guest {
            parent_start_index,
            invocation: None,
        }
    } else {
        StreamConsumerObservation::Host
    };
    let session_key = StreamRegistrationInvocation::Local(uuid::Uuid::from_u128(501).into());
    let reader_id = LocalStreamReaderId {
        introducing_oplog_index: OplogIndex::from_u64(1),
        binding_slot: reader_slot,
    };
    let source_offset = StreamOffset::new(OplogIndex::from_u64(10), 0);
    let record = if terminal {
        StreamSessionRecord::ConsumerTerminal(StreamConsumerTerminalRecord {
            reobserves: None,
            format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
            observation,
            session_key,
            reader_id,
            source_offset,
            consumer_read_ordinal: 1,
            authored_by: golem_common::base_model::durable_stream::StreamTerminalAuthor::Guest,
            terminal: StreamTerminal::Finished,
        })
    } else {
        StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
            reobserves: None,
            format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
            observation,
            session_key,
            reader_id,
            source_offset,
            consumer_read_ordinal: 0,
            value: vec![42],
            packed_u8: true,
            recursive_mappings: vec![],
        })
    };
    let summary = golem_common::model::oplog::DurableStreamEventSummary::session(&record);
    OplogEntry::stream_session(None, OplogPayload::Inline(Box::new(record)), summary, None)
}

fn reobserved_item(original: OplogIndex, slot: u32) -> OplogEntry {
    let mut entry = consumer_observation(slot, true, false);
    let OplogEntry::StreamSession {
        record: OplogPayload::Inline(record),
        ..
    } = &mut entry
    else {
        unreachable!()
    };
    let StreamSessionRecord::ConsumerItemValue(item) = record.as_mut() else {
        unreachable!()
    };
    item.reobserves = Some(original);
    entry
}

#[test]
async fn stream_reobservation_reports_an_expired_original_below_the_snapshot() {
    let original = OplogIndex::from_u64(2);
    let snapshot = original.next();
    let retained = snapshot.next();
    let oplog = Arc::new(InMemoryOplog {
        retention: OplogRetention::at_boundary(retained, ComponentRevision::INITIAL),
        ..InMemoryOplog::new()
    });
    *oplog.entries.lock().unwrap() = vec![
        OplogEntry::recovery_succeeded(),
        consumer_observation(7, true, false),
        remove_retry_policy(),
        reobserved_item(original, 7),
    ];

    let error = test_replay_state(
        test_agent_id(),
        oplog.clone(),
        DeletedRegions::from_regions([OplogRegion::from_index_range(original..=snapshot)]),
        Some(snapshot),
    )
    .await
    .unwrap_err();

    assert!(matches!(error, WorkerExecutorError::OplogFailed {
        failure: OplogFailure::Expired { retained_start }, ..
    } if retained_start == retained));
    assert_eq!(*oplog.reads.lock().unwrap(), [retained]);
}

#[test]
async fn stream_reobservation_rejects_an_original_of_another_kind_at_the_replacement() {
    let original = OplogIndex::from_u64(2);
    let replacement = original.next();
    let oplog = Arc::new(InMemoryOplog::new());
    *oplog.entries.lock().unwrap() = vec![
        OplogEntry::recovery_succeeded(),
        OplogEntry::suspend(),
        reobserved_item(original, 7),
    ];

    let error = test_replay_state(test_agent_id(), oplog.clone(), DeletedRegions::new(), None)
        .await
        .unwrap_err();

    assert!(
        matches!(error, WorkerExecutorError::UnexpectedOplogEntry { divergence }
        if divergence.oplog_index == replacement)
    );
    assert_eq!(
        *oplog.reads.lock().unwrap(),
        [OplogIndex::INITIAL, original, replacement]
    );
}

#[test]
async fn stream_reobservation_reports_an_unavailable_external_original_at_its_own_index() {
    let original = OplogIndex::from_u64(2);
    let mut source = consumer_observation(7, true, false);
    let OplogEntry::StreamSession { record, .. } = &mut source else {
        unreachable!()
    };
    *record = OplogPayload::External {
        payload_id: PayloadId::new(),
        md5_hash: vec![1; 16],
        cached: None,
    };
    let oplog = Arc::new(InMemoryOplog::new());
    *oplog.entries.lock().unwrap() = vec![
        OplogEntry::recovery_succeeded(),
        source,
        reobserved_item(original, 7),
    ];

    let error = test_replay_state(
        test_agent_id(),
        oplog.clone(),
        DeletedRegions::from_regions([OplogRegion::from_index_range(original..=original)]),
        None,
    )
    .await
    .unwrap_err();

    // The transient error carries the payload index only in its diagnostic.
    assert!(
        matches!(error, WorkerExecutorError::RecoveryRequired { details, .. }
        if details.contains(&format!("oplog index {original}")))
    );
    assert_eq!(
        *oplog.reads.lock().unwrap(),
        [OplogIndex::INITIAL, original, original.next()]
    );
}

#[test]
async fn stream_reobservation_validates_against_the_replaced_snapshot_prefix_during_growth() {
    let original = OplogIndex::from_u64(2);
    let snapshot = OplogIndex::from_u64(3);
    let target = OplogIndex::from_u64(4);
    let replacement = target.next();
    let oplog = Arc::new(InMemoryOplog::new());
    *oplog.entries.lock().unwrap() = vec![
        OplogEntry::recovery_succeeded(),
        consumer_observation(7, true, false),
        remove_retry_policy(),
        start_now(),
    ];
    let replay = test_replay_state(
        test_agent_id(),
        oplog.clone(),
        DeletedRegions::from_regions([OplogRegion::from_index_range(original..=snapshot)]),
        Some(snapshot),
    )
    .await
    .unwrap();
    oplog.reads.lock().unwrap().clear();
    oplog
        .entries
        .lock()
        .unwrap()
        .push(reobserved_item(original, 8));

    let error = replay.set_replay_target(replacement).await.unwrap_err();
    assert!(matches!(
        error,
        WorkerExecutorError::UnexpectedOplogEntry { divergence } if divergence.oplog_index == replacement
    ));
    assert_eq!(replay.replay_target(), target);
    assert_eq!(*oplog.reads.lock().unwrap(), [replacement]);

    oplog.reads.lock().unwrap().clear();
    *oplog.entries.lock().unwrap().last_mut().unwrap() = reobserved_item(original, 7);
    replay.set_replay_target(replacement).await.unwrap();
    assert_eq!(*oplog.reads.lock().unwrap(), [replacement]);
    assert_eq!(replay.replay_target(), replacement);
}

#[test]
async fn stream_reobservation_uses_the_reexposed_deleted_original_after_truncation() {
    let original = OplogIndex::from_u64(3);
    let replacement = original.next();
    let oplog = Arc::new(InMemoryOplog::new());
    *oplog.entries.lock().unwrap() = vec![
        OplogEntry::recovery_succeeded(),
        start_now(),
        consumer_observation(7, true, false),
        reobserved_item(original, 7),
    ];
    let replay = test_replay_state(
        test_agent_id(),
        oplog.clone(),
        DeletedRegions::from_regions([OplogRegion::from_index_range(original..=original)]),
        None,
    )
    .await
    .unwrap();
    replay
        .set_replay_target(OplogIndex::from_u64(2))
        .await
        .unwrap();
    oplog.entries.lock().unwrap()[2] = consumer_observation(9, true, false);
    oplog.reads.lock().unwrap().clear();

    let error = replay.set_replay_target(replacement).await.unwrap_err();
    assert!(matches!(
        error,
        WorkerExecutorError::UnexpectedOplogEntry { divergence } if divergence.oplog_index == replacement
    ));
    assert_eq!(*oplog.reads.lock().unwrap(), [original, replacement]);
}

fn attachment_terminal_observation(guest: bool, parent: Option<OplogIndex>) -> OplogEntry {
    use golem_common::model::durable_stream::StreamConsumerObservation;
    use golem_common::model::oplog::attachment::{
        ToolAttachmentId, ToolAttachmentReadObservation, ToolAttachmentReadOutcome,
        ToolAttachmentSlot,
    };
    OplogEntry::ToolAttachmentRead {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: parent,
        observation: Box::new(ToolAttachmentReadObservation {
            attachment: ToolAttachmentId {
                creation_start: OplogIndex::INITIAL,
                slot: ToolAttachmentSlot::Stdout,
            },
            logical_invocation: uuid::Uuid::from_u128(4).into(),
            observation: if guest {
                StreamConsumerObservation::Guest {
                    parent_start_index: parent,
                    invocation: None,
                }
            } else {
                StreamConsumerObservation::Host
            },
            ordinal: 0,
            read_attempt_ordinal: 2,
            outcome: ToolAttachmentReadOutcome::Eof {
                terminal_index: OplogIndex::from_u64(3),
            },
            reobserves: None,
        }),
        payload: None,
    }
}

fn attachment_index_fixture(payload: OplogPayload<Vec<u8>>) -> Vec<OplogEntry> {
    use golem_common::model::oplog::attachment::{
        AcceptedAttachmentWriteEnd, ToolAttachmentReadOutcome,
    };
    use golem_common::model::oplog::payload::tool_attachment::{
        ToolAttachmentWriteOutcome, ToolAttachmentWriteRequest,
    };
    use golem_common::model::oplog::{
        HostRequestToolAttachmentWrite, HostResponseToolAttachmentWrite,
    };
    let mut read = attachment_terminal_observation(true, None);
    let OplogEntry::ToolAttachmentRead {
        observation,
        payload: body,
        ..
    } = &mut read
    else {
        unreachable!()
    };
    observation.outcome =
        ToolAttachmentReadOutcome::TypedChunk(AcceptedAttachmentWriteEnd(OplogIndex::from_u64(3)));
    *body = Some(payload);
    let request = HostRequestToolAttachmentWrite {
        request: ToolAttachmentWriteRequest::new(observation.attachment, 0, b"abc"),
    };
    let mut start = start_named(HostFunctionName::GolemToolOutputWrite);
    let OplogEntry::Start {
        request: recorded, ..
    } = &mut start
    else {
        unreachable!()
    };
    *recorded = Some(OplogPayload::Inline(Box::new(request.into())));
    let mut end = end_for(2, 0);
    let OplogEntry::End { response, .. } = &mut end else {
        unreachable!()
    };
    *response = Some(OplogPayload::Inline(Box::new(
        HostResponseToolAttachmentWrite {
            outcome: ToolAttachmentWriteOutcome::Accepted,
        }
        .into(),
    )));
    vec![start_now(), start, end, read]
}

#[test]
async fn attachment_index_excludes_custom_owned_effects_but_preserves_ordinary_reconstruction() {
    use golem_common::model::oplog::HostRequestToolAttachmentWrite;
    use golem_common::model::oplog::attachment::{
        AcceptedAttachmentWriteEnd, ToolAttachmentId, ToolAttachmentReadOutcome, ToolAttachmentSlot,
    };
    use golem_common::model::oplog::payload::tool_attachment::ToolAttachmentWriteRequest;

    for completed_custom in [false, true] {
        for nested_tool in [false, true] {
            let fixture = attachment_index_fixture(OplogPayload::Inline(Box::new(b"abc".to_vec())));
            let attachment = ToolAttachmentId {
                creation_start: OplogIndex::INITIAL,
                slot: ToolAttachmentSlot::Stdout,
            };
            let custom_request = ToolAttachmentWriteRequest::new(attachment, 0, b"abc");
            let ordinary_request = ToolAttachmentWriteRequest::new(attachment, 1, b"abc");
            let mut tool = start_now();
            let OplogEntry::Start {
                parent_start_index,
                observational_owner,
                ..
            } = &mut tool
            else {
                unreachable!()
            };
            *parent_start_index = Some(OplogIndex::INITIAL);
            *observational_owner = nested_tool.then(|| OplogIndex::from_u64(2));
            let mut custom_write = fixture[1].clone();
            let OplogEntry::Start {
                parent_start_index,
                observational_owner,
                ..
            } = &mut custom_write
            else {
                unreachable!()
            };
            *parent_start_index = Some(OplogIndex::from_u64(3));
            *observational_owner = (!nested_tool).then(|| OplogIndex::from_u64(2));
            let mut custom_accept = fixture[2].clone();
            let OplogEntry::End { start_index, .. } = &mut custom_accept else {
                unreachable!()
            };
            *start_index = OplogIndex::from_u64(4);
            let mut read = fixture[3].clone();
            let OplogEntry::ToolAttachmentRead { observation, .. } = &mut read else {
                unreachable!()
            };
            observation.outcome = ToolAttachmentReadOutcome::TypedChunk(
                AcceptedAttachmentWriteEnd(OplogIndex::from_u64(5)),
            );
            let mut ordinary_write = fixture[1].clone();
            let OplogEntry::Start {
                parent_start_index,
                request,
                ..
            } = &mut ordinary_write
            else {
                unreachable!()
            };
            *parent_start_index = Some(OplogIndex::from_u64(8));
            *request = Some(OplogPayload::Inline(Box::new(
                HostRequestToolAttachmentWrite {
                    request: ordinary_request.clone(),
                }
                .into(),
            )));
            let mut ordinary_accept = fixture[2].clone();
            let OplogEntry::End { start_index, .. } = &mut ordinary_accept else {
                unreachable!()
            };
            *start_index = OplogIndex::from_u64(9);
            let replay = replay_state_over(vec![
                OplogEntry::RecoverySucceeded {
                    timestamp: Timestamp::now_utc(),
                },
                custom_start("custom", 0, Some(1), 1),
                tool,
                custom_write,
                custom_accept,
                read,
                if completed_custom {
                    custom_end(2, 0)
                } else {
                    remove_retry_policy()
                },
                custom_start_without_invocation_id(
                    "ordinary-scope",
                    HostRequest::NoInput(HostRequestNoInput {}),
                    Some(1),
                ),
                ordinary_write,
                ordinary_accept,
            ])
            .await;

            // Rebuilding an extended target must preserve the same ownership classification.
            replay
                .set_replay_target(OplogIndex::from_u64(3))
                .await
                .unwrap();
            replay
                .set_replay_target(OplogIndex::from_u64(10))
                .await
                .unwrap();
            assert!(
                replay
                    .historical_tool_attachment_write(&custom_request)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                replay
                    .historical_tool_attachment_write(&ordinary_request)
                    .unwrap()
                    .unwrap()
                    .start,
                OplogIndex::from_u64(9)
            );
            assert_eq!(
                replay
                    .hydrate_tool_attachment_observation(OplogIndex::from_u64(6), 3)
                    .await
                    .unwrap()
                    .2,
                Some(b"abc".to_vec())
            );
            assert!(replay.has_open_tool_attachments());
            let fence = replay.await_tool_attachment_reconstruction(OplogIndex::INITIAL);
            tokio::pin!(fence);
            assert!(futures::poll!(fence.as_mut()).is_pending());
            replay
                .complete_tool_attachment_reconstruction(OplogIndex::from_u64(9))
                .unwrap();
            assert!(matches!(
                futures::poll!(fence.as_mut()),
                std::task::Poll::Ready(Ok(()))
            ));
            assert!(!replay.has_open_tool_attachments());
        }
    }
}

fn attachment_terminal_prefix() -> Vec<OplogEntry> {
    use golem_common::model::oplog::attachment::{
        ByteStreamCloseCause, ToolAttachmentId, ToolAttachmentSlot, ToolAttachmentTerminal,
    };
    use golem_common::model::oplog::payload::tool_attachment::ToolAttachmentTerminalOutcome;
    use golem_common::model::oplog::{
        HostRequestToolAttachmentFinish, HostResponseToolAttachmentTerminalResult,
    };
    let mut start = start_named(HostFunctionName::GolemToolOutputFinish);
    let OplogEntry::Start { request, .. } = &mut start else {
        unreachable!()
    };
    *request = Some(OplogPayload::Inline(Box::new(
        HostRequestToolAttachmentFinish {
            attachment: ToolAttachmentId {
                creation_start: OplogIndex::INITIAL,
                slot: ToolAttachmentSlot::Stdout,
            },
            operation_ordinal: 1,
        }
        .into(),
    )));
    let mut end = end_for(2, 0);
    let OplogEntry::End { response, .. } = &mut end else {
        unreachable!()
    };
    *response = Some(OplogPayload::Inline(Box::new(
        HostResponseToolAttachmentTerminalResult {
            outcome: ToolAttachmentTerminalOutcome::Selected(ToolAttachmentTerminal::Application(
                ByteStreamCloseCause::Finished,
            )),
        }
        .into(),
    )));
    vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start,
        end,
    ]
}

#[test]
async fn attachment_index_hydrates_external_body_only_on_demand() {
    use golem_common::model::oplog::attachment::{ToolAttachmentId, ToolAttachmentSlot};
    use golem_common::model::oplog::payload::tool_attachment::ToolAttachmentWriteRequest;

    let oplog = Arc::new(InMemoryOplog::new());
    let id = PayloadId::new();
    let hash = vec![1];
    *oplog.entries.lock().unwrap() = attachment_index_fixture(OplogPayload::External {
        payload_id: id.clone(),
        md5_hash: hash.clone(),
        cached: None,
    });
    // The body is deliberately unavailable during indexing.
    let replay = test_replay_state(test_agent_id(), oplog.clone(), DeletedRegions::new(), None)
        .await
        .unwrap();
    let request = ToolAttachmentWriteRequest::new(
        ToolAttachmentId {
            creation_start: OplogIndex::INITIAL,
            slot: ToolAttachmentSlot::Stdout,
        },
        0,
        b"abc",
    );
    let backing = replay
        .historical_tool_attachment_write(&request)
        .unwrap()
        .unwrap();
    assert_eq!(backing.start, OplogIndex::from_u64(2));
    assert_eq!(backing.end.0, OplogIndex::from_u64(3));
    assert_eq!(backing.original_typed_read, Some(OplogIndex::from_u64(4)));
    assert!(replay.last_replayed_index() < backing.end.0);
    assert!(
        replay
            .historical_tool_attachment_write(&ToolAttachmentWriteRequest::new(
                request.attachment,
                0,
                b"abd"
            ))
            .is_err()
    );
    replay
        .validate_tool_attachment_regenerated_bytes(
            golem_common::model::oplog::attachment::AcceptedAttachmentWriteEnd(
                OplogIndex::from_u64(3),
            ),
            b"abc",
        )
        .await
        .expect("typed regeneration must not download a consumer payload");
    assert!(
        replay
            .hydrate_tool_attachment_observation(OplogIndex::from_u64(4), 3)
            .await
            .is_err()
    );
    oplog.external_payloads.lock().await.push((
        id.clone(),
        hash.clone(),
        golem_common::serialization::serialize(&b"abd".to_vec()).unwrap(),
    ));
    assert!(
        replay
            .hydrate_tool_attachment_observation(OplogIndex::from_u64(4), 3)
            .await
            .is_err(),
        "same-length corrupted bytes must fail before consumer delivery"
    );
    oplog.external_payloads.lock().await.clear();
    oplog.external_payloads.lock().await.push((
        id,
        hash,
        golem_common::serialization::serialize(&b"abc".to_vec()).unwrap(),
    ));
    {
        let _storage_blocked = oplog.external_payloads.lock().await;
        let hydration = replay.hydrate_tool_attachment_observation(OplogIndex::from_u64(4), 2);
        tokio::pin!(hydration);
        assert!(
            matches!(
                futures::poll!(hydration.as_mut()),
                std::task::Poll::Ready(Err(_))
            ),
            "oversized history must fail before waiting for payload storage"
        );
    }
    let (source, read, bytes) = replay
        .hydrate_tool_attachment_observation(OplogIndex::from_u64(4), 3)
        .await
        .unwrap();
    assert_eq!(bytes.as_ref().unwrap().capacity(), 3);
    assert_eq!(bytes, Some(b"abc".to_vec()));
    assert_eq!(
        replay.tool_attachment_observation(read.attachment, &read.logical_invocation, 0),
        Some((source, Some((source, 2))))
    );
    assert_eq!(
        replay.historical_tool_attachment_write(&request).unwrap(),
        Some(backing)
    );
    let reconstructed = test_replay_state(
        test_agent_id(),
        oplog,
        DeletedRegions::from_regions([OplogRegion::from_range(2..=4)]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        reconstructed.tool_attachment_observation(read.attachment, &read.logical_invocation, 0),
        None
    );
    replay
        .set_replay_target(OplogIndex::from_u64(3))
        .await
        .unwrap();
    assert_eq!(
        replay.tool_attachment_observation(read.attachment, &read.logical_invocation, 0),
        None
    );
}

#[test]
async fn attachment_index_validates_raw_slice_against_regenerated_argument() {
    use golem_common::model::oplog::attachment::{
        AcceptedAttachmentWriteEnd, ToolAttachmentReadOutcome,
    };
    let accepted = AcceptedAttachmentWriteEnd(OplogIndex::from_u64(3));
    for (body, valid) in [(b"b", true), (b"x", false)] {
        let oplog = Arc::new(InMemoryOplog::new());
        let mut entries = attachment_index_fixture(OplogPayload::Inline(Box::new(body.to_vec())));
        let OplogEntry::ToolAttachmentRead { observation, .. } = &mut entries[3] else {
            unreachable!()
        };
        observation.outcome = ToolAttachmentReadOutcome::RawBytes {
            end: accepted,
            offset: 1,
            length: 1,
        };
        *oplog.entries.lock().unwrap() = entries;
        let replay = test_replay_state(test_agent_id(), oplog, DeletedRegions::new(), None)
            .await
            .unwrap();
        assert_eq!(
            replay
                .validate_tool_attachment_regenerated_bytes(accepted, b"abc")
                .await
                .is_ok(),
            valid
        );
    }
}

#[test]
async fn attachment_index_crossed_acceptance_does_not_wait_for_cursor() {
    use golem_common::model::oplog::attachment::AcceptedAttachmentWriteEnd;

    let oplog = Arc::new(InMemoryOplog::new());
    *oplog.entries.lock().unwrap() =
        attachment_index_fixture(OplogPayload::Inline(Box::new(b"abc".to_vec())));
    let replay = test_replay_state(test_agent_id(), oplog, DeletedRegions::new(), None)
        .await
        .unwrap();
    let start = OplogIndex::from_u64(2);
    let end = AcceptedAttachmentWriteEnd(OplogIndex::from_u64(3));
    assert!(replay.last_replayed_index() < end.0);
    replay
        .await_tool_attachment_acceptance(start)
        .await
        .unwrap();
    let _gate = replay.cursor.advance_gate.clone().lock_owned().await;
    let mut acceptance = std::pin::pin!(replay.await_tool_attachment_acceptance(start));
    assert!(matches!(
        futures::poll!(acceptance.as_mut()),
        std::task::Poll::Ready(Ok(actual)) if actual == end
    ));
}

#[test]
async fn attachment_index_retains_deleted_original_for_reobservation() {
    let oplog = Arc::new(InMemoryOplog::new());
    let mut entries = attachment_index_fixture(OplogPayload::Inline(Box::new(b"abc".to_vec())));
    let mut reobservation = entries[3].clone();
    let OplogEntry::ToolAttachmentRead {
        entity_parent_start_index,
        observation,
        payload,
        ..
    } = &mut reobservation
    else {
        unreachable!()
    };
    let replacement_parent = OplogIndex::from_u64(2);
    *entity_parent_start_index = Some(replacement_parent);
    observation.reobserves = Some(OplogIndex::from_u64(4));
    observation.read_attempt_ordinal = 5;
    *payload = None;
    entries.push(reobservation);
    *oplog.entries.lock().unwrap() = entries;
    let replay = test_replay_state(
        test_agent_id(),
        oplog.clone(),
        DeletedRegions::from_regions([OplogRegion::from_range(4..=4)]),
        None,
    )
    .await
    .unwrap();
    oplog.reads.lock().unwrap().clear();
    assert_eq!(
        replay
            .tool_attachment_parent(OplogIndex::from_u64(5))
            .await
            .unwrap(),
        Some(replacement_parent)
    );
    let (source, read, bytes) = replay
        .hydrate_tool_attachment_observation(OplogIndex::from_u64(5), 3)
        .await
        .unwrap();
    assert!(oplog.reads.lock().unwrap().is_empty());
    assert_eq!(source, OplogIndex::from_u64(4));
    assert_eq!(bytes, Some(b"abc".to_vec()));
    assert_eq!(read.read_attempt_ordinal, 5);
    assert_eq!(read.reobserves, Some(source));
    assert_eq!(
        replay.tool_attachment_observation(read.attachment, &read.logical_invocation, 0),
        Some((source, Some((OplogIndex::from_u64(5), 5))))
    );
    replay
        .set_replay_target(OplogIndex::from_u64(3))
        .await
        .unwrap();
    replay
        .set_replay_target(OplogIndex::from_u64(5))
        .await
        .unwrap();
    let accepted =
        golem_common::model::oplog::attachment::AcceptedAttachmentWriteEnd(OplogIndex::from_u64(3));
    replay
        .validate_tool_attachment_regenerated_bytes(accepted, b"abc")
        .await
        .unwrap();
    assert!(
        replay
            .validate_tool_attachment_regenerated_bytes(accepted, b"abd")
            .await
            .is_err(),
        "growing the replay horizon must restore producer-request validation"
    );
    assert!(
        replay
            .hydrate_tool_attachment_observation(OplogIndex::from_u64(5), 3)
            .await
            .is_ok()
    );
    assert!(
        test_replay_state(
            test_agent_id(),
            oplog,
            DeletedRegions::from_regions([OplogRegion::from_range(3..=4)]),
            None
        )
        .await
        .is_err()
    );
}

#[test]
async fn attachment_terminal_index_preserves_source_across_target_changes() {
    let oplog = Arc::new(InMemoryOplog::new());
    let mut entries = attachment_terminal_prefix();
    let original = attachment_terminal_observation(true, None);
    let mut replacement = original.clone();
    let OplogEntry::ToolAttachmentRead { observation, .. } = &mut replacement else {
        unreachable!()
    };
    observation.reobserves = Some(OplogIndex::from_u64(4));
    let read = *observation.clone();
    entries.extend([original, replacement]);
    *oplog.entries.lock().unwrap() = entries;
    let replay = test_replay_state(
        test_agent_id(),
        oplog,
        DeletedRegions::from_regions([OplogRegion::from_range(4..=4)]),
        None,
    )
    .await
    .unwrap();
    for target in [5, 4, 5] {
        replay
            .set_replay_target(OplogIndex::from_u64(target))
            .await
            .unwrap();
        assert_eq!(
            replay.tool_attachment_observation(read.attachment, &read.logical_invocation, 0),
            Some((
                OplogIndex::from_u64(4),
                (target == 5).then_some((OplogIndex::from_u64(5), 2))
            )),
        );
    }
}

#[test]
#[test_r::timeout("10s")]
async fn attachment_terminal_restores_without_a_surviving_host_waiter() {
    use crate::durable_host::tool::attachment::{
        AttachmentMemory, AttachmentRead, attachment_pair,
    };
    use golem_common::model::oplog::attachment::{ToolAttachmentId, ToolAttachmentSlot};

    let mut entries = attachment_terminal_prefix();
    entries.push(remove_retry_policy());
    let replay = replay_state_over(entries).await;
    let identity = ToolAttachmentId {
        creation_start: OplogIndex::INITIAL,
        slot: ToolAttachmentSlot::Stdout,
    };
    let (producer, consumer, _) = attachment_pair(8, AttachmentMemory::inert());
    producer.configure_live();
    producer.writer().set_identity(identity);
    replay
        .register_tool_attachment(identity, &producer.controller())
        .unwrap();
    let read = consumer.read_next();
    tokio::pin!(read);
    assert!(futures::poll!(&mut read).is_pending());
    // No host waiter claims the terminal call. Cursor crossing still restores its accepted End.
    assert_eq!(
        replay.get_oplog_entry(None).await.unwrap().0,
        OplogIndex::from_u64(4)
    );
    assert!(matches!(read.await, AttachmentRead::End));
}

#[test]
async fn attachment_index_rejects_invalid_acceptance_and_reobservation() {
    for case in 0..5 {
        let oplog = Arc::new(InMemoryOplog::new());
        let mut entries = attachment_index_fixture(OplogPayload::Inline(Box::new(b"abc".to_vec())));
        if case == 0 {
            entries[2] = remove_retry_policy();
        }
        if case == 4 {
            let OplogEntry::End { response, .. } = &mut entries[2] else {
                unreachable!()
            };
            *response = Some(OplogPayload::Inline(Box::new(golem_common::model::oplog::HostResponseToolAttachmentWrite {
                outcome: golem_common::model::oplog::payload::tool_attachment::ToolAttachmentWriteOutcome::Empty,
            }.into())));
        }
        let OplogEntry::ToolAttachmentRead {
            observation,
            payload,
            ..
        } = &mut entries[3]
        else {
            unreachable!()
        };
        match case {
            1 => {
                observation.attachment.slot =
                    golem_common::model::oplog::attachment::ToolAttachmentSlot::Stderr
            }
            2 => {
                observation.reobserves = Some(OplogIndex::from_u64(2));
                *payload = None;
            }
            3 => {
                *payload = None;
            }
            _ => {}
        }
        *oplog.entries.lock().unwrap() = entries;
        assert!(
            test_replay_state(test_agent_id(), oplog, DeletedRegions::new(), None)
                .await
                .is_err()
        );
    }
}

#[test]
#[test_r::timeout("10s")]
async fn completed_entity_body_detects_unconsumed_attachment_read() {
    for guest in [false, true] {
        let parent = OplogIndex::from_u64(4);
        let mut entries = attachment_terminal_prefix();
        entries.extend([
            start_now(),
            attachment_terminal_observation(guest, Some(parent)),
            end_for(4, 42),
        ]);
        let rs = replay_state_over(entries).await;
        let terminal = rs
            .claim_concurrent_start(
                &HostFunctionName::GolemToolOutputFinish,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        rs.await_resolution(terminal).await.unwrap();
        let handle = rs
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        assert_eq!(
            rs.unconsumed_scope_head(parent, HashSet::new())
                .await
                .unwrap(),
            Some(OplogIndex::from_u64(5)),
        );
        let mut resolution = Box::pin(rs.await_resolution(handle));
        assert!(futures::poll!(resolution.as_mut()).is_pending());
        let barrier = rs
            .await_stream_observation(OplogIndex::from_u64(5))
            .await
            .unwrap();
        assert!(futures::poll!(resolution.as_mut()).is_pending());
        barrier.acknowledge();
        assert!(matches!(
            resolution.await.unwrap(),
            Resolution::Completed { .. }
        ));
    }
}

#[test]
#[test_r::timeout("10s")]
async fn custom_subtree_attachment_observation_does_not_block_resolution() {
    let mut entries = attachment_terminal_prefix();
    let invocation_id = DurableInvocationId::new(OplogIndex::from_u64(4), 1);
    entries.extend([
        unpinned_invocation_started(),
        with_invocation_id(custom_start("outer", 1, None, 1), 4, 1),
        attachment_terminal_observation(true, Some(OplogIndex::from_u64(5))),
        custom_end(5, 10),
    ]);
    let rs = replay_state_over(entries).await;
    let terminal = rs
        .claim_concurrent_start(
            &HostFunctionName::GolemToolOutputFinish,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(terminal).await.unwrap();
    enter_invocation(&rs).await;
    let claimed = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("outer".into()),
        &DurableFunctionType::ReadRemote,
        None,
        invocation_id,
    )
    .await
    .unwrap();
    assert_eq!(
        rs.unconsumed_scope_head(OplogIndex::from_u64(5), HashSet::new())
            .await
            .unwrap(),
        None
    );
    assert!(matches!(
        rs.await_resolution_outcome(claimed.handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));
}

#[test]
#[test_r::timeout("10s")]
async fn custom_subtree_guest_observation_does_not_block_resolution() {
    for complete in [true, false] {
        let mut observation = consumer_observation(0, true, false);
        if let OplogEntry::StreamSession { record, .. } = &mut observation
            && let OplogPayload::Inline(record) = record
            && let golem_common::model::durable_stream::StreamSessionRecord::ConsumerItemValue(
                record,
            ) = record.as_mut()
        {
            record.observation =
                golem_common::model::durable_stream::StreamConsumerObservation::Guest {
                    parent_start_index: Some(OplogIndex::from_u64(3)),
                    invocation: None,
                };
        }
        let mut entries = vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            unpinned_invocation_started(),
            custom_start("outer", 1, None, 1),
            observation,
        ];
        if complete {
            entries.push(custom_end(3, 10));
        }
        let rs = replay_state_over(entries).await;
        enter_invocation(&rs).await;
        let claimed = claim_custom_start(
            &rs,
            &HostFunctionName::Custom("outer".to_string()),
            &DurableFunctionType::ReadRemote,
            None,
            test_invocation_id(1),
        )
        .await
        .unwrap();
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            rs.await_resolution_outcome(claimed.handle),
        )
        .await
        .expect("a custom subtree has no replaying guest read observer")
        .unwrap();
        assert!(matches!(
            (complete, outcome),
            (
                true,
                ResolutionOutcome::Resolved(Resolution::Completed { .. })
            ) | (false, ResolutionOutcome::Incomplete)
        ));
    }
}

#[test]
#[test_r::timeout("10s")]
async fn replay_consumer_observations_reserve_item_and_terminal_guest_boundaries() {
    for terminal in [false, true] {
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            consumer_observation(1, true, terminal),
            remove_retry_policy(),
            consumer_observation(0, true, terminal),
            remove_retry_policy(),
        ])
        .await;
        let mut next = Box::pin(rs.get_oplog_entry(None));
        // Force the reader to yield holding the advance gate, as a cooperative-budget yield
        // between the two lock acquisitions can do even without contention.
        let state = rs.cursor.state.lock().await;
        assert!(futures::poll!(tokio::task::unconstrained(next.as_mut())).is_pending());
        assert!(rs.cursor.advance_gate.try_lock().is_err());
        drop(state);
        // Keep driving the pending reader while the observation acquires its boundary.
        let b = tokio::select! {
            biased;
            result = next.as_mut() => panic!("reader crossed an unacknowledged observation: {result:?}"),
            boundary = rs.await_stream_observation(OplogIndex::from_u64(2)) => boundary.unwrap(),
        };
        assert!(
            futures::poll!(next.as_mut()).is_pending(),
            "an unrelated reader cannot acknowledge B"
        );
        b.acknowledge();
        assert_eq!(next.await.unwrap().0, OplogIndex::from_u64(3));
        let a = rs
            .await_stream_observation(OplogIndex::from_u64(4))
            .await
            .unwrap();
        let mut next = Box::pin(rs.get_oplog_entry(None));
        assert!(
            futures::poll!(next.as_mut()).is_pending(),
            "an unrelated reader cannot acknowledge A"
        );
        a.acknowledge();
        assert_eq!(next.await.unwrap().0, OplogIndex::from_u64(5));
    }
}

#[test]
#[test_r::timeout("10s")]
async fn replay_outcome_consumption_has_its_own_boundary_after_eof() {
    use golem_common::model::durable_stream::StreamSessionRecord;

    let eof = consumer_observation(0, true, true);
    let mut outcome = eof.clone();
    let OplogEntry::StreamSession {
        record: OplogPayload::Inline(record),
        ..
    } = &mut outcome
    else {
        unreachable!()
    };
    let StreamSessionRecord::ConsumerTerminal(terminal) = record.as_ref() else {
        unreachable!()
    };
    **record = StreamSessionRecord::ConsumerOutcome(terminal.clone());
    let replay = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        eof,
        remove_retry_policy(),
        outcome,
        remove_retry_policy(),
    ])
    .await;

    let eof = replay
        .await_stream_observation(OplogIndex::from_u64(2))
        .await
        .unwrap();
    eof.acknowledge();
    assert_eq!(
        replay.get_oplog_entry(None).await.unwrap().0,
        OplogIndex::from_u64(3)
    );
    let mut next = Box::pin(replay.get_oplog_entry(None));
    assert!(
        futures::poll!(next.as_mut()).is_pending(),
        "EOF does not acknowledge the outcome"
    );
    let outcome = replay
        .await_stream_observation(OplogIndex::from_u64(4))
        .await
        .unwrap();
    assert!(
        futures::poll!(next.as_mut()).is_pending(),
        "preparing the outcome is not consumption"
    );
    outcome.acknowledge();
    assert_eq!(next.await.unwrap().0, OplogIndex::from_u64(5));
}

#[test]
#[test_r::timeout("10s")]
async fn failed_stream_observation_preserves_divergence_for_positional_readers() {
    for terminal in [false, true] {
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            consumer_observation(0, true, terminal),
            remove_retry_policy(),
        ])
        .await;
        let mut next = Box::pin(rs.get_oplog_entry(None));
        assert!(futures::poll!(next.as_mut()).is_pending());
        let failure = rs.fail_stream_observation(OplogIndex::from_u64(2));
        assert!(matches!(
            failure,
            WorkerExecutorError::UnexpectedOplogEntry { .. }
        ));
        assert_eq!(next.await.unwrap_err(), failure);
        // New cursor transactions must retain the same typed failure as an already parked read.
        assert_eq!(rs.get_oplog_entry(None).await.unwrap_err(), failure);
        assert!(rs.last_replayed_index() < OplogIndex::from_u64(2));
    }
}

#[test]
async fn invocation_boundary_after_guest_observation_preserves_finished_or_incomplete_tail() {
    for finished in [false, true] {
        let mut entries = vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            consumer_observation(0, true, true),
            stdout_log("after-consumption"),
        ];
        if finished {
            entries.push(invocation_finished());
        }
        let rs = replay_state_over(entries).await;
        let barrier = rs
            .await_stream_observation(OplogIndex::from_u64(2))
            .await
            .unwrap();
        barrier.acknowledge();
        assert_eq!(
            rs.get_oplog_entry_agent_invocation_finished(&replayed_invocation_id())
                .await
                .unwrap()
                .is_some(),
            finished,
            "deferred hint skipping must distinguish a recorded finish from a natural tail"
        );
    }
}

#[test]
async fn replay_host_projection_observations_remain_skippable_hints() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        consumer_observation(0, false, false),
        consumer_observation(0, false, true),
        remove_retry_policy(),
    ])
    .await;
    assert_eq!(
        rs.get_oplog_entry(None).await.unwrap().0,
        OplogIndex::from_u64(4)
    );
}

// Keep the test-r paths in replay_state::tests.
include!("tests/guest_stream_observation.rs");

#[test]
async fn replay_delivery_marker_skips_following_hints_after_guest_boundary() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        delivered_for(2),
        stdout_log("after-delivery"),
        start_now(),
        end_for(6, 43),
    ])
    .await;
    let first = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(first).await.unwrap();

    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(4), None)
        .await
        .unwrap();
    barrier.acknowledge();

    let second = tokio::time::timeout(
        Duration::from_secs(1),
        rs.claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ),
    )
    .await
    .expect("a hint after the delivery marker must not strand the replay cursor")
    .unwrap();
    assert_eq!(second.start_idx(), OplogIndex::from_u64(6));
    match rs.await_resolution(second).await.unwrap() {
        Resolution::Completed { end_idx, .. } => {
            assert_eq!(end_idx, OplogIndex::from_u64(7));
        }
        other => panic!("expected the second call to complete, got {other:?}"),
    }
}

#[test]
async fn span_closed_hints_do_not_change_claims_or_delivery_bounding() {
    fn span_closed(resource_start_index: u64) -> OplogEntry {
        OplogEntry::SpanClosed {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            resource_start_index: Some(OplogIndex::from_u64(resource_start_index)),
            span_finished: golem_common::model::oplog::SpanFinished {
                span_id: golem_common::model::invocation_context::SpanId::generate(),
                finished_at: Timestamp::now_utc(),
                outcome: golem_common::model::oplog::SpanOutcome::Completed,
            },
        }
    }

    // [RecoverySucceeded, Start(2), SpanClosed, End(2→4), SpanClosed, Delivered(2→6), SpanClosed,
    //  Start(8), End(8→9)] — a guest that released resources at other points than the recorded
    // run claims the same calls and passes the same delivery marker.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        span_closed(1),
        end_for(2, 42),
        span_closed(2),
        delivered_for(2),
        span_closed(2),
        start_now(),
        end_for(8, 43),
    ])
    .await;
    let first = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(first.start_idx(), OplogIndex::from_u64(2));
    match tokio::time::timeout(Duration::from_secs(5), rs.await_resolution(first))
        .await
        .expect("a SpanClosed inside the call must not park its resolution")
        .unwrap()
    {
        Resolution::Completed {
            end_idx,
            delivery_marker,
            ..
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(4));
            assert_eq!(delivery_marker, Some(OplogIndex::from_u64(6)));
        }
        other => panic!("expected the first call to complete, got {other:?}"),
    }

    let barrier = tokio::time::timeout(
        Duration::from_secs(5),
        rs.await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(6), None),
    )
    .await
    .expect("a SpanClosed between the End and the marker must not hold delivery")
    .unwrap();
    barrier.acknowledge();

    let second = tokio::time::timeout(
        Duration::from_secs(5),
        rs.claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ),
    )
    .await
    .expect("a SpanClosed after the marker must not strand the replay cursor")
    .unwrap();
    assert_eq!(second.start_idx(), OplogIndex::from_u64(8));
    match rs.await_resolution(second).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(9)),
        other => panic!("expected the second call to complete, got {other:?}"),
    }
}

#[test]
async fn optional_reader_waits_at_delivery_marker_before_testing_later_entry() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        delivered_for(2),
        remove_retry_policy(),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(handle).await.unwrap();

    let optional =
        rs.try_get_oplog_entry(|entry| matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
    tokio::pin!(optional);
    assert!(
        futures::poll!(optional.as_mut()).is_pending(),
        "a completion marker is a replay barrier, not a predicate mismatch"
    );

    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(4), None)
        .await
        .unwrap();
    assert!(
        futures::poll!(optional.as_mut()).is_pending(),
        "the optional reader must remain blocked until guest delivery"
    );
    barrier.acknowledge();
    assert_eq!(optional.await.unwrap().unwrap().0, OplogIndex::from_u64(5));
}

#[test]
async fn identity_claim_does_not_scan_past_delivery_marker() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        delivered_for(2),
        start_now(),
        end_for(5, 43),
    ])
    .await;
    let first = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(first).await.unwrap();

    let second = rs.claim_concurrent_start(
        &HostFunctionName::MonotonicClockNow,
        &DurableFunctionType::ReadLocal,
    );
    tokio::pin!(second);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), second.as_mut())
            .await
            .is_err(),
        "an identity claim must not scan ahead to a Start after the delivery marker"
    );

    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(4), None)
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), second.as_mut())
            .await
            .is_err()
    );
    barrier.acknowledge();
    assert_eq!(second.await.unwrap().start_idx(), OplogIndex::from_u64(5));
}

#[test]
#[test_r::timeout("10s")]
async fn claim_adopts_retained_start_behind_its_own_delivery_marker() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(A=2→4), End(B=3→5), Delivered(B=3) at 6,
    // Delivered(A=2) at 7]. Draining A's terminal retains B together with its End and parks the
    // cursor at B's delivery marker. B's claim must adopt the retained Start
    // instead of reporting itself blocked by the marker that only B's own delivery can release.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(2, 42),
        end_for(3, 43),
        delivered_for(3),
        delivered_for(2),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_a.start_idx(), OplogIndex::from_u64(2));
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(rs.has_unclaimed_retained_starts());

    let handle_b = tokio::time::timeout(
        Duration::from_millis(500),
        rs.claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ),
    )
    .await
    .expect("the retained Start must be claimable while its own delivery marker heads the cursor")
    .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));
    assert!(!rs.has_unclaimed_retained_starts());
    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed {
            end_idx,
            delivery_marker,
            ..
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(5));
            assert_eq!(delivery_marker, Some(OplogIndex::from_u64(6)));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn markerless_completed_end_resolves_without_delivery_marker() {
    // The recorded run crashed after the `End` became durable but before the completion crossed
    // to the guest, so no `CompletionDelivered` marker follows. The resolution must expose that
    // as `delivery_marker: None` — the deferred accessor path tail-gates such completions.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed {
            end_idx,
            delivery_marker,
            ..
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(3));
            assert_eq!(delivery_marker, None);
        }
        other => panic!("expected markerless completion, got {other:?}"),
    }
}

#[test]
async fn await_natural_tail_end_returns_once_tail_drains() {
    // After the markerless call is claimed and resolved, the remaining tail holds only its own
    // awaited `End` terminal and a trailing hint — entries the drain loop consumes without a
    // positional owner — so the tail-gated waiter exhausts the tail and returns.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        stdout_log("crash tail hint"),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(handle).await.unwrap();

    rs.await_natural_tail_end(None).await.unwrap();
    assert!(rs.at_replay_tail());
}

#[test]
async fn await_natural_tail_end_waits_for_positionally_owned_entry() {
    // The crash tail contains a real entry (`RemoveRetryPolicy`) owned by the replaying guest:
    // the tail-gated waiter must park until the guest's positional reader consumes it, and only
    // then observe the exhausted tail. Delivering earlier could make the replayed guest skip
    // recorded entries — the crash window this gate closes.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        remove_retry_policy(),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(handle).await.unwrap();

    let waiter = rs.await_natural_tail_end(None);
    tokio::pin!(waiter);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), waiter.as_mut())
            .await
            .is_err(),
        "the tail-gated waiter must park while a positionally-owned entry remains"
    );

    let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(4));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));

    waiter.await.unwrap();
    assert!(rs.at_replay_tail());
}

#[test]
async fn await_natural_tail_end_propagates_delivery_failure() {
    // Poisoning replay (a delivery boundary fired while a completion was still tail-gated) must
    // wake and fail a parked tail waiter instead of leaving it parked forever.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        remove_retry_policy(),
    ])
    .await;

    let waiter = rs.await_natural_tail_end(None);
    tokio::pin!(waiter);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), waiter.as_mut())
            .await
            .is_err()
    );

    rs.fail_tail_delivery(OplogIndex::from_u64(1), "test poisoning");
    let err = waiter.await.expect_err("the poisoned waiter must fail");
    assert!(
        err.to_string().contains("test poisoning"),
        "unexpected error: {err}"
    );
}

#[test]
async fn destructor_resolution_parks_only_after_owned_cursor_work() {
    use crate::durable_host::tail_work::TailWorkTracker;

    for cancel_wait in [false, true] {
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_now(),
            remove_retry_policy(),
            end_for(2, 42),
        ])
        .await;
        let handle = rs
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        let tracker = TailWorkTracker::new();
        let activity = tracker.activity();
        let lock = rs.cursor.state.lock().await;
        let mut waiter = Box::pin(rs.await_resolution_outcome_for_drop(handle, Some(&activity)));
        assert!(futures::poll!(waiter.as_mut()).is_pending());
        assert_eq!(tracker.active_count(), 1, "queued cursor work stays active");
        drop(lock);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), waiter.as_mut())
                .await
                .is_err()
        );
        assert_eq!(tracker.active_count(), 0, "sibling-history wait parks");

        let lock = rs.cursor.state.lock().await;
        rs.cursor.progress.notify_waiters();
        assert!(futures::poll!(waiter.as_mut()).is_pending());
        assert_eq!(tracker.active_count(), 1, "cursor re-entry stays active");
        drop(lock);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), waiter.as_mut())
                .await
                .is_err()
        );
        assert_eq!(tracker.active_count(), 0);

        if cancel_wait {
            drop(waiter);
        } else {
            let (_, entry) = rs.get_oplog_entry(None).await.unwrap();
            assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
            assert!(matches!(
                waiter.await.unwrap(),
                ResolutionOutcome::Resolved(Resolution::Completed { .. })
            ));
        }
        assert_eq!(
            tracker.active_count(),
            1,
            "completion and cancellation restore activity"
        );
        drop(activity);
        assert_eq!(tracker.active_count(), 0);
    }
}

#[test]
#[test_r::timeout("10s")]
async fn retained_resolution_survives_abandoning_its_ordinary_awaiter() {
    use crate::durable_host::tail_work::TailWorkTracker;

    for dropped_at in 0..3 {
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_now(),
            remove_retry_policy(),
            end_for(2, 73),
        ])
        .await;
        let handle = rs
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        let tracker = TailWorkTracker::new();
        let (handle, mut cleanup) = handle.retain(rs.clone(), tracker.activity());
        let lock = if dropped_at == 1 {
            Some(rs.cursor.state.lock().await)
        } else {
            None
        };
        let mut ordinary = Box::pin(rs.await_resolution_outcome(handle));
        if dropped_at != 0 {
            assert!(futures::poll!(ordinary.as_mut()).is_pending());
        }
        drop(ordinary);
        drop(lock);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut cleanup)
                .await
                .is_err()
        );
        assert_eq!(tracker.active_count(), 0, "sibling history stays passive");
        let (_, entry) = rs.get_oplog_entry(None).await.unwrap();
        assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
        let outcome = cleanup.await.unwrap();
        let ResolutionOutcome::Resolved(Resolution::Completed {
            end_idx,
            response: Some(response),
            ..
        }) = outcome
        else {
            panic!("the retained resolver must preserve the original terminal");
        };
        assert_eq!(end_idx, OplogIndex::from_u64(4));
        assert_eq!(
            inline_response(response),
            HostResponse::MonotonicClockTimestamp(HostResponseMonotonicClockTimestamp {
                nanos: 73
            })
        );
        assert_eq!(tracker.active_count(), 0);
    }
}

#[test]
async fn await_natural_tail_end_parks_only_after_owned_cursor_work() {
    use crate::durable_host::tail_work::TailWorkTracker;

    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        remove_retry_policy(),
    ])
    .await;
    let tracker = TailWorkTracker::new();
    let activity = tracker.activity();
    let lock = rs.cursor.state.lock().await;
    let mut waiter = Box::pin(rs.await_natural_tail_end(Some(&activity)));
    assert!(futures::poll!(waiter.as_mut()).is_pending());
    assert_eq!(
        tracker.active_count(),
        1,
        "a queued cursor operation stays active"
    );
    drop(lock);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), waiter.as_mut())
            .await
            .is_err()
    );
    assert_eq!(
        tracker.active_count(),
        0,
        "only the passive progress wait parks"
    );

    // A notification does not authorize delivery, and re-entering the cursor must be active.
    let lock = rs.cursor.state.lock().await;
    rs.cursor.progress.notify_waiters();
    assert!(futures::poll!(waiter.as_mut()).is_pending());
    assert_eq!(tracker.active_count(), 1);
    drop(lock);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), waiter.as_mut())
            .await
            .is_err()
    );
    assert_eq!(tracker.active_count(), 0);

    let (_, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
    waiter.await.unwrap();
    assert_eq!(
        tracker.active_count(),
        1,
        "continuation is active before delivery"
    );
    drop(activity);
    assert_eq!(tracker.active_count(), 0);
}

#[test]
async fn await_natural_tail_end_park_restores_activity_on_error_and_drop() {
    use crate::durable_host::tail_work::TailWorkTracker;

    for poison in [false, true] {
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            remove_retry_policy(),
        ])
        .await;
        let tracker = TailWorkTracker::new();
        let activity = tracker.activity();
        let mut waiter = Box::pin(rs.await_natural_tail_end(Some(&activity)));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), waiter.as_mut())
                .await
                .is_err()
        );
        assert_eq!(tracker.active_count(), 0);
        if poison {
            rs.fail_tail_delivery(OplogIndex::from_u64(1), "parked failure");
            assert!(
                waiter
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("parked failure")
            );
        } else {
            drop(waiter);
        }
        assert_eq!(tracker.active_count(), 1);
        drop(activity);
        assert_eq!(tracker.active_count(), 0);
    }
}

fn unpinned_wallet_pin() -> InvocationWalletPin {
    InvocationWalletPin {
        wallet_token: WalletVersionToken {
            wallet_id_hash: [3; 32],
            generation: 0,
        },
        pinned_card_ids: Vec::new(),
        scope_card_id: None,
    }
}

fn unpinned_invocation_started() -> OplogEntry {
    invocation_started(unpinned_wallet_pin())
}

#[test]
#[test_r::timeout("30s")]
async fn deferred_observation_missing_contents_does_not_claim_distinct_id_trailers() {
    let id = test_invocation_id(7);
    let trailers_id = test_invocation_id(8);
    let mut start = start_named(HostFunctionName::P3HttpRequestTrailersWrite);
    let OplogEntry::Start { invocation_id, .. } = &mut start else {
        unreachable!()
    };
    *invocation_id = Some(trailers_id);
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        start,
        end_for(3, 23),
    ])
    .await;
    enter_invocation(&rs).await;
    let mut contents = Box::pin(
        rs.claim_start_for_store_with_observation(
            StartClaim::unowned(
                &HostFunctionName::P3HttpRequestContentsWrite,
                &DurableFunctionType::ReadLocal,
            )
            .with_invocation_id(Some(id)),
            false,
            |_, _| {},
            None,
            true,
        ),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), contents.as_mut())
            .await
            .is_err()
    );
    let ReplayStartClaimOutcome::Claimed { handle, .. } = rs
        .claim_start_or_replay_end(
            StartClaim::unowned(
                &HostFunctionName::P3HttpRequestTrailersWrite,
                &DurableFunctionType::ReadLocal,
            )
            .with_invocation_id(Some(trailers_id)),
        )
        .await
        .unwrap()
    else {
        panic!("the missing contents observation must leave the trailers Start unclaimed");
    };
    assert_eq!(handle.start_idx(), OplogIndex::from_u64(3));
    rs.await_resolution(handle).await.unwrap();
    assert!(matches!(
        contents.await.unwrap(),
        ReplayStartClaimOutcome::ReplayEnded
    ));

    for (function, parent, mismatched) in [
        (
            HostFunctionName::P3HttpRequestContentsWrite,
            Some(OplogIndex::from_u64(2)),
            StartIdentityField::Parent,
        ),
        (
            HostFunctionName::P3HttpRequestTrailersWrite,
            None,
            StartIdentityField::FunctionName,
        ),
    ] {
        let mut start = start_named(function.clone());
        let OplogEntry::Start {
            invocation_id,
            parent_start_index,
            ..
        } = &mut start
        else {
            unreachable!()
        };
        *invocation_id = Some(id);
        *parent_start_index = parent;
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            unpinned_invocation_started(),
            start,
            end_for(3, 23),
        ])
        .await;
        enter_invocation(&rs).await;
        let result = rs
            .claim_start_for_store_with_observation(
                StartClaim::unowned(
                    &HostFunctionName::P3HttpRequestContentsWrite,
                    &DurableFunctionType::ReadLocal,
                )
                .with_invocation_id(Some(id)),
                false,
                |_, _| {},
                None,
                true,
            )
            .await;
        match result {
            Err(error) => assert_start_divergence(
                &error,
                3,
                function,
                HostFunctionName::P3HttpRequestContentsWrite,
                &[mismatched],
            ),
            _ => panic!("a different function or parent with the same identity must diverge"),
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn completion_delivery_marker_in_later_invocation_parks_only_until_its_invocation() {
    use crate::durable_host::tail_work::TailWorkTracker;

    // Invocation A records the End at 4; invocation B consumes the result and records its
    // marker at 7. Replaying A must not wait for B's history while counted as active.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        owned_start_now(2),
        end_for(3, 42),
        invocation_finished(),
        unpinned_invocation_started(),
        delivered_for(3),
        invocation_finished(),
    ])
    .await;
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("invocation A starts");
    let handle = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    rs.await_resolution(handle).await.unwrap();

    let tracker = TailWorkTracker::new();
    let activity = tracker.activity();
    let mut delivery = Box::pin(rs.await_completion_delivery(
        OplogIndex::from_u64(3),
        OplogIndex::from_u64(7),
        Some(&activity),
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), delivery.as_mut())
            .await
            .is_err()
    );
    assert_eq!(
        tracker.active_count(),
        0,
        "a delivery marker recorded after the invocation finish must not keep that invocation active"
    );

    assert!(read_invocation_finished(&rs).await.unwrap().is_some());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), delivery.as_mut())
            .await
            .is_err()
    );
    assert_eq!(
        tracker.active_count(),
        0,
        "the next invocation's AgentInvocationStarted still lies before the marker"
    );

    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("invocation B starts");
    let barrier = delivery.await.unwrap();
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(7));
    assert_eq!(
        tracker.active_count(),
        1,
        "the wait is active once its marker belongs to the current invocation"
    );
    barrier.acknowledge();
    assert!(read_invocation_finished(&rs).await.unwrap().is_some());
    drop(activity);
    assert_eq!(tracker.active_count(), 0);
}

#[test]
#[test_r::timeout("30s")]
async fn completion_delivery_marker_in_same_invocation_stays_active() {
    use crate::durable_host::tail_work::TailWorkTracker;

    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        owned_start_now(2),
        end_for(3, 42),
        remove_retry_policy(),
        delivered_for(3),
        invocation_finished(),
    ])
    .await;
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("invocation starts");
    let handle = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    rs.await_resolution(handle).await.unwrap();

    let tracker = TailWorkTracker::new();
    let activity = tracker.activity();
    let mut delivery = Box::pin(rs.await_completion_delivery(
        OplogIndex::from_u64(3),
        OplogIndex::from_u64(6),
        Some(&activity),
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), delivery.as_mut())
            .await
            .is_err()
    );
    assert_eq!(
        tracker.active_count(),
        1,
        "settlement must wait for a delivery marker recorded inside the same invocation"
    );

    let (_, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
    let barrier = delivery.await.unwrap();
    barrier.acknowledge();
    assert!(read_invocation_finished(&rs).await.unwrap().is_some());
    drop(activity);
    assert_eq!(tracker.active_count(), 0);
}

#[test]
#[test_r::timeout("60s")]
async fn delivery_waits_sharing_a_later_invocation_boundary_park_without_oplog_reads() {
    use crate::durable_host::tail_work::TailWorkTracker;

    // Invocation A records `CALLS` completed calls and then a tail longer than one read chunk
    // before it finishes. Invocation B records every delivery marker.
    const CALLS: u64 = 16;
    const TAIL: u64 = 2500;
    let start_of = |call: u64| OplogIndex::from_u64(3 + 2 * call);
    let mut entries = vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
    ];
    for call in 0..CALLS {
        entries.push(owned_start_now(2));
        entries.push(end_for(start_of(call).as_u64(), call));
    }
    entries.extend((0..TAIL).map(|_| remove_retry_policy()));
    entries.push(invocation_finished());
    let finish = OplogIndex::from_u64(entries.len() as u64);
    entries.push(unpinned_invocation_started());
    let marker_of = |call: u64| OplogIndex::from_u64(finish.as_u64() + 2 + call);
    entries.extend((0..CALLS).map(|call| delivered_for(start_of(call).as_u64())));
    entries.push(invocation_finished());
    let (rs, oplog) = replay_state_and_oplog_over(entries).await;

    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("invocation A starts");
    for _ in 0..CALLS {
        let handle = rs
            .claim_owned_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
                OplogIndex::from_u64(2),
            )
            .await
            .unwrap();
        rs.await_resolution(handle).await.unwrap();
    }
    assert_eq!(rs.invocation_finish_before(marker_of(0)), Some(finish));

    let tracker = TailWorkTracker::new();
    let activities = (0..CALLS).map(|_| tracker.activity()).collect::<Vec<_>>();
    let mut deliveries = (0..CALLS)
        .map(|call| {
            Box::pin(rs.await_completion_delivery(
                start_of(call),
                marker_of(call),
                Some(&activities[call as usize]),
            ))
        })
        .collect::<Vec<_>>();
    let reads_before_waits = oplog.reads.lock().unwrap().len();
    for _ in 0..3 {
        for delivery in &mut deliveries {
            assert!(
                tokio::time::timeout(Duration::from_millis(5), delivery.as_mut())
                    .await
                    .is_err()
            );
        }
    }
    assert_eq!(
        tracker.active_count(),
        0,
        "every wait for a marker after the invocation finish parks"
    );
    let cursor = rs.last_replayed_index();
    let read_while_waiting = oplog.reads.lock().unwrap()[reads_before_waits..]
        .iter()
        .copied()
        .filter(|index| index.as_u64() > cursor.as_u64() + CHUNK_SIZE)
        .collect::<Vec<_>>();
    assert!(
        read_while_waiting.is_empty(),
        "the waits read the oplog beyond the cursor chunk to find their boundary: {} reads",
        read_while_waiting.len()
    );

    for _ in 0..TAIL {
        let (_, entry) = rs.get_oplog_entry(None).await.unwrap();
        assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
    }
    assert!(read_invocation_finished(&rs).await.unwrap().is_some());
    assert_eq!(
        rs.invocation_finish_before(marker_of(0)),
        Some(finish.next()),
        "the next invocation's AgentInvocationStarted is the boundary after the finish"
    );
    for delivery in &mut deliveries {
        assert!(
            tokio::time::timeout(Duration::from_millis(5), delivery.as_mut())
                .await
                .is_err()
        );
    }
    assert_eq!(
        tracker.active_count(),
        0,
        "every wait stays passive until the next invocation starts"
    );

    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("invocation B starts");
    assert_eq!(rs.invocation_finish_before(marker_of(0)), None);
    for delivery in deliveries {
        delivery.await.unwrap().acknowledge();
    }
    assert_eq!(
        tracker.active_count(),
        CALLS as usize,
        "every wait is active once its marker belongs to the current invocation"
    );
    assert!(read_invocation_finished(&rs).await.unwrap().is_some());
    drop(activities);
    assert_eq!(tracker.active_count(), 0);
}

#[test]
#[test_r::timeout("30s")]
async fn delivery_wait_behind_a_deleted_invocation_finish_stays_active() {
    use crate::durable_host::tail_work::TailWorkTracker;

    // A deleted region hides the invocation boundary at 5..=6, so the marker at 8 belongs to the
    // invocation that recorded the End at 4.
    let entries = vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        owned_start_now(2),
        end_for(3, 42),
        invocation_finished(),
        unpinned_invocation_started(),
        remove_retry_policy(),
        delivered_for(3),
        invocation_finished(),
    ];
    let marker = OplogIndex::from_u64(8);
    let visible = replay_state_over(entries.clone()).await;
    visible
        .get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("invocation starts");
    assert_eq!(
        visible.invocation_finish_before(marker),
        Some(OplogIndex::from_u64(5))
    );

    let oplog = Arc::new(InMemoryOplog::new());
    for entry in entries {
        oplog.add(entry).await.unwrap();
    }
    let rs = test_replay_state(
        test_agent_id(),
        oplog as Arc<dyn Oplog>,
        DeletedRegions::from_regions([OplogRegion::from_range(5..=6)]),
        None,
    )
    .await
    .unwrap();
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("invocation starts");
    assert_eq!(rs.invocation_finish_before(marker), None);
    let handle = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    rs.await_resolution(handle).await.unwrap();

    let tracker = TailWorkTracker::new();
    let activity = tracker.activity();
    let mut delivery =
        Box::pin(rs.await_completion_delivery(OplogIndex::from_u64(3), marker, Some(&activity)));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), delivery.as_mut())
            .await
            .is_err()
    );
    assert_eq!(
        tracker.active_count(),
        1,
        "a deleted invocation finish must not park the wait"
    );

    let (_, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
    delivery.await.unwrap().acknowledge();
    assert!(read_invocation_finished(&rs).await.unwrap().is_some());
    drop(activity);
    assert_eq!(tracker.active_count(), 0);
}

#[test]
#[test_r::timeout("30s")]
async fn invocation_boundaries_follow_replay_target_shrink_and_regrowth() {
    use crate::durable_host::tail_work::TailWorkTracker;

    let (rs, oplog) = replay_state_and_oplog_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        owned_start_now(2),
        end_for(3, 42),
        invocation_finished(),
        unpinned_invocation_started(),
        delivered_for(3),
        invocation_finished(),
    ])
    .await;
    let finish = OplogIndex::from_u64(5);
    let marker = OplogIndex::from_u64(7);
    // The invocation's own AgentInvocationStarted is a boundary until the cursor consumed it.
    assert_eq!(
        rs.invocation_finish_before(marker),
        Some(OplogIndex::from_u64(2))
    );
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("invocation A starts");
    assert_eq!(rs.invocation_finish_before(marker), Some(finish));

    rs.set_replay_target(OplogIndex::from_u64(4)).await.unwrap();
    assert_eq!(
        rs.invocation_finish_before(marker),
        None,
        "a finish after the replay target is not visible"
    );
    rs.set_replay_target(finish).await.unwrap();
    assert_eq!(rs.invocation_finish_before(marker), Some(finish));
    rs.set_replay_target(OplogIndex::from_u64(4)).await.unwrap();
    rs.set_replay_target(OplogIndex::from_u64(8)).await.unwrap();
    assert_eq!(rs.invocation_finish_before(marker), Some(finish));

    let handle = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    rs.await_resolution(handle).await.unwrap();

    let tracker = TailWorkTracker::new();
    let activity = tracker.activity();
    let mut delivery =
        Box::pin(rs.await_completion_delivery(OplogIndex::from_u64(3), marker, Some(&activity)));
    let reads = oplog.reads.lock().unwrap().len();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), delivery.as_mut())
            .await
            .is_err()
    );
    assert_eq!(
        tracker.active_count(),
        0,
        "the rediscovered finish parks the wait"
    );
    assert!(
        oplog.reads.lock().unwrap()[reads..]
            .iter()
            .all(|index| *index <= finish),
        "the wait read past the invocation finish"
    );

    assert!(read_invocation_finished(&rs).await.unwrap().is_some());
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("invocation B starts");
    delivery.await.unwrap().acknowledge();
    assert!(read_invocation_finished(&rs).await.unwrap().is_some());
    drop(activity);
    assert_eq!(tracker.active_count(), 0);
}

#[test]
async fn replay_delivery_barriers_preserve_adjacent_callback_order() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(2, 42),
        end_for(3, 43),
        delivered_for(2),
        delivered_for(3),
        remove_retry_policy(),
    ])
    .await;
    let a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(a).await.unwrap();
    rs.await_resolution(b).await.unwrap();

    let barrier_a = rs
        .await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(6), None)
        .await
        .unwrap();
    let barrier_b =
        rs.await_completion_delivery(OplogIndex::from_u64(3), OplogIndex::from_u64(7), None);
    tokio::pin!(barrier_b);
    assert!(
        futures::poll!(barrier_b.as_mut()).is_pending(),
        "B's delivery marker must remain blocked until A reaches the guest"
    );

    barrier_a.acknowledge();
    let barrier_b = barrier_b.await.unwrap();
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(7));
    barrier_b.acknowledge();
    assert_eq!(
        rs.get_oplog_entry(None).await.unwrap().0,
        OplogIndex::from_u64(8)
    );
}

#[test]
async fn dropped_replay_delivery_barrier_fails_later_cursor_work() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        delivered_for(2),
        remove_retry_policy(),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(handle).await.unwrap();
    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(4), None)
        .await
        .unwrap();
    drop(barrier);

    let error = rs
        .get_oplog_entry(None)
        .await
        .expect_err("an unacknowledged recorded delivery must fail replay");
    assert!(
        error
            .to_string()
            .contains("dropped before the recorded guest-delivery boundary"),
        "unexpected error: {error}"
    );
}

#[test]
#[test_r::timeout("10s")]
async fn claim_rechecks_retention_after_initial_miss_without_losing_its_gate_queue_position() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        start_now(),
        end_for(4, 43),
        delivered_for(2),
        remove_retry_policy(),
    ])
    .await;
    let a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let gate = rs.cursor.advance_gate.clone().lock_owned().await;
    let (missed, observed_miss) = tokio::sync::oneshot::channel();
    *rs.cursor.retained_claim_miss.lock().unwrap() = Some(missed);
    let claim_state = rs.clone();
    let claim = tokio::spawn(async move {
        claim_state
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
    });
    observed_miss.await.unwrap();
    // The claim is already queued, but its Start has not yet become retained. Advancing with
    // the gate's current owner retains B and transfers that same gate to A's delivery barrier.
    let mut tx = rs.cursor.tx_with_gate(gate).await.unwrap();
    let gate = tx
        .consume_delivery_boundary(Some(OplogIndex::from_u64(2)), OplogIndex::from_u64(6), None)
        .await
        .unwrap()
        .unwrap();
    let barrier = ReplayDeliveryBarrier::new(
        rs.clone(),
        "CompletionDelivered at 6 for durable call Start at 2".to_string(),
        gate,
    );
    rs.cursor.finish_tx(tx);
    let b = tokio::time::timeout(Duration::from_secs(2), claim)
        .await
        .expect("progress must recheck retained state even though the gate remains held")
        .unwrap()
        .unwrap();
    assert_eq!(b.start_idx(), OplogIndex::from_u64(4));
    assert!(
        matches!(rs.await_resolution(b).await.unwrap(), Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(5))
    );
    let mut fence = Box::pin(rs.fence_owned_cursor_ops());
    assert_pending(
        &mut fence,
        "a cleanup fence cannot bypass the delivery owner",
    )
    .await;
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(6));
    barrier.acknowledge();
    fence.await.unwrap();
    rs.await_resolution(a).await.unwrap();
}

#[test]
#[test_r::timeout("10s")]
async fn completed_retained_start_resolves_while_another_delivery_holds_the_gate() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        start_now(),
        end_for(4, 43),
        delivered_for(2),
        remove_retry_policy(),
    ])
    .await;
    let a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(a).await.unwrap();
    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(6), None)
        .await
        .unwrap();
    assert!(rs.has_unclaimed_retained_starts());

    // Acquiring the barrier proves that the delivery owns the gate before B starts its claim.
    let b = tokio::time::timeout(
        Duration::from_secs(2),
        rs.claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ),
    )
    .await
    .expect("a retained Start claim must not wait for another call's guest boundary")
    .unwrap();
    assert_eq!(b.start_idx(), OplogIndex::from_u64(4));
    let resolution = tokio::time::timeout(Duration::from_secs(2), rs.await_resolution(b))
        .await
        .expect("a retained terminal must not wait for another call's guest boundary")
        .unwrap();
    assert!(
        matches!(resolution, Resolution::Completed { end_idx, delivery_marker: None, .. }
        if end_idx == OplogIndex::from_u64(5))
    );
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(6));
    barrier.acknowledge();
    assert_eq!(
        rs.get_oplog_entry(None).await.unwrap().0,
        OplogIndex::from_u64(7)
    );
}

#[test]
#[test_r::timeout("10s")]
async fn open_retained_start_claims_but_its_later_terminal_waits_for_delivery_acknowledgement() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        start_now(),
        delivered_for(2),
        end_for(4, 43),
        remove_retry_policy(),
    ])
    .await;
    let a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(a).await.unwrap();
    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(5), None)
        .await
        .unwrap();
    assert!(rs.has_unclaimed_retained_starts());
    let b = tokio::time::timeout(
        Duration::from_secs(2),
        rs.claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ),
    )
    .await
    .expect("an open retained Start claim must not wait for delivery acknowledgement")
    .unwrap();
    assert_eq!(b.start_idx(), OplogIndex::from_u64(4));
    let mut resolution = Box::pin(rs.await_resolution(b));
    assert_pending(&mut resolution, "the terminal after the delivery marker").await;
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));
    barrier.acknowledge();
    assert!(
        matches!(resolution.await.unwrap(), Resolution::Completed { end_idx, delivery_marker: None, .. }
        if end_idx == OplogIndex::from_u64(6))
    );
}

#[test]
#[test_r::timeout("10s")]
async fn unobserved_owned_delivery_barrier_result_latches_delivery_failure() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        delivered_for(2),
        remove_retry_policy(),
    ])
    .await;
    let call = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(call).await.unwrap();
    let gate = rs.cursor.advance_gate.clone().lock_owned().await;
    let progress = rs.cursor.progress.notified();
    tokio::pin!(progress);
    progress.as_mut().enable();
    let mut delivery = Box::pin(rs.await_completion_delivery(
        OplogIndex::from_u64(2),
        OplogIndex::from_u64(4),
        None,
    ));
    assert!(futures::poll!(delivery.as_mut()).is_pending());
    // The acquired gate prevents the spawned marker operation from completing before its
    // waiter is cancelled. Progress then proves that operation consumed the marker.
    drop(delivery);
    drop(gate);
    progress.await;
    let error = rs
        .fence_owned_cursor_ops()
        .await
        .expect_err("discarding an owned delivery result must poison replay");
    assert!(
        error
            .to_string()
            .contains("dropped before the recorded guest-delivery boundary"),
        "unexpected error: {error}"
    );
    let error = rs
        .get_oplog_entry(None)
        .await
        .expect_err("delivery failure must stay latched");
    assert!(
        error
            .to_string()
            .contains("dropped before the recorded guest-delivery boundary"),
        "unexpected error: {error}"
    );
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(4));
}

#[test]
#[test_r::timeout("10s")]
async fn cancelled_owned_cursor_waiter_keeps_cleanup_fence_pending_until_transaction_finishes() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        remove_retry_policy(),
    ])
    .await;
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let mut operation = Box::pin(rs.run_owned_cursor_op(move |state| async move {
        state
            .with_tx(async move |_| {
                entered.send(()).unwrap();
                released.await.unwrap();
                Ok(())
            })
            .await
    }));
    assert!(futures::poll!(operation.as_mut()).is_pending());
    ready.await.unwrap();
    drop(operation);
    let mut fence = Box::pin(rs.fence_owned_cursor_ops());
    assert_pending(&mut fence, "cleanup after cancelling the cursor waiter").await;
    release.send(()).unwrap();
    fence.await.unwrap();
    assert_eq!(
        rs.get_oplog_entry(None).await.unwrap().0,
        OplogIndex::from_u64(2)
    );
}

#[test]
async fn marker_in_deleted_region_delivers_end_normally() {
    // A CompletionDiscarded marker inside a deleted region belongs to an abandoned timeline:
    // the still-visible End must be delivered normally.
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        discarded_for(2),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let skipped =
        golem_common::model::regions::DeletedRegionsBuilder::from_regions([OplogRegion {
            start: OplogIndex::from_u64(4),
            end: OplogIndex::from_u64(4),
        }])
        .build();
    let rs = test_replay_state(test_agent_id(), oplog, skipped, None)
        .await
        .expect("failed to build replay state");
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed {
            end_idx, response, ..
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(3));
            assert!(response.is_some());
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn reverted_completion_marker_can_be_replaced_and_reconstructed() {
    for old_marker in [delivered_for(2), discarded_for(2)] {
        for delivered in [true, false] {
            for grow_target in [false, true] {
                let oplog: Arc<dyn Oplog> = Arc::new(InMemoryOplog::new());
                for entry in [
                    OplogEntry::RecoverySucceeded {
                        timestamp: Timestamp::now_utc(),
                    },
                    start_now(),
                    end_for(2, 42),
                ] {
                    oplog.add(entry).await.unwrap();
                }
                let dropped_region = OplogRegion {
                    start: OplogIndex::from_u64(4),
                    end: OplogIndex::from_u64(4),
                };
                let suffix = [
                    old_marker.clone(),
                    OplogEntry::revert(
                        dropped_region.clone(),
                        ComponentRevision::INITIAL,
                        Box::new(golem_common::model::caller::Caller::anonymous()),
                    ),
                    if delivered {
                        delivered_for(2)
                    } else {
                        discarded_for(2)
                    },
                ];
                if !grow_target {
                    for entry in &suffix {
                        oplog.add(entry.clone()).await.unwrap();
                    }
                }
                let rs = test_replay_state(
                    test_agent_id(),
                    oplog.clone(),
                    DeletedRegions::from_regions([dropped_region]),
                    None,
                )
                .await
                .expect("a deleted marker must not conflict with its replacement");
                if grow_target {
                    for entry in suffix {
                        oplog.add(entry).await.unwrap();
                    }
                    rs.set_replay_target(OplogIndex::from_u64(6))
                        .await
                        .expect("target growth must ignore deleted completion markers");
                }
                let handle = rs
                    .claim_concurrent_start(
                        &HostFunctionName::MonotonicClockNow,
                        &DurableFunctionType::ReadLocal,
                    )
                    .await
                    .unwrap();
                match rs.await_resolution(handle).await.unwrap() {
                    Resolution::Completed {
                        end_idx,
                        delivery_marker,
                        response,
                        ..
                    } if delivered => {
                        assert_eq!(end_idx, OplogIndex::from_u64(3));
                        assert_eq!(delivery_marker, Some(OplogIndex::from_u64(6)));
                        assert!(response.is_some());
                    }
                    Resolution::CompletedButDiscarded {
                        end_idx,
                        marker_idx,
                        response,
                    } if !delivered => {
                        assert_eq!(end_idx, OplogIndex::from_u64(3));
                        assert_eq!(marker_idx, OplogIndex::from_u64(6));
                        assert!(response.is_some());
                    }
                    other => panic!("expected the replacement completion, got {other:?}"),
                }
            }
        }
    }
}

#[test]
async fn delivered_marker_with_deleted_start_is_skipped_as_orphan() {
    // The deleted Start/End belong to an abandoned timeline. Their surviving delivery marker is
    // therefore an orphan hint and must not strand positional replay before the next kept entry.
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        remove_retry_policy(),
        start_now(),
        end_for(2, 42),
        delivered_for(2),
        remove_retry_policy(),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let skipped =
        golem_common::model::regions::DeletedRegionsBuilder::from_regions([OplogRegion {
            start: OplogIndex::from_u64(2),
            end: OplogIndex::from_u64(3),
        }])
        .build();
    let rs = test_replay_state(test_agent_id(), oplog, skipped, None)
        .await
        .expect("failed to build replay state");

    let (index, entry) = tokio::time::timeout(Duration::from_millis(100), rs.get_oplog_entry(None))
        .await
        .expect("an orphan CompletionDelivered marker must not block replay")
        .expect("the next kept entry must remain readable");
    assert_eq!(index, OplogIndex::from_u64(5));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
}

#[test]
async fn duplicate_completion_discarded_markers_fail_construction() {
    // Two markers referencing the same Start is oplog corruption; the upfront scan rejects it.
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        remove_retry_policy(),
        start_now(),
        end_for(2, 42),
        discarded_for(2),
        discarded_for(2),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let err = test_replay_state(test_agent_id(), oplog, DeletedRegions::default(), None)
        .await
        .expect_err("duplicate markers must fail replay state construction");
    assert!(
        err.to_string().contains("CompletionDiscarded"),
        "unexpected error: {err}"
    );
}

#[test]
async fn conflicting_completion_markers_fail_construction() {
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        remove_retry_policy(),
        start_now(),
        end_for(2, 42),
        delivered_for(2),
        discarded_for(2),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let err = test_replay_state(test_agent_id(), oplog, DeletedRegions::default(), None)
        .await
        .expect_err("conflicting markers must fail replay state construction");
    assert!(
        err.to_string().contains("CompletionDelivered")
            && err.to_string().contains("CompletionDiscarded"),
        "unexpected error: {err}"
    );
}

#[test]
async fn marker_recorded_at_runtime_is_visible_to_replay() {
    // record_discarded_completion feeds the same map as the upfront scan: a marker appended
    // live by this instance must park a later re-replay of its End exactly like a scanned
    // marker (e.g. after a drop-override restart). The marker is appended to the oplog and
    // the replay target grown over it, mirroring the live flow; growing over the
    // already-recorded marker must be idempotent, not a duplicate-marker error.
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let rs = test_replay_state(
        test_agent_id(),
        oplog.clone(),
        DeletedRegions::default(),
        None,
    )
    .await
    .expect("failed to build replay state");
    let marker_idx = oplog.add(discarded_for(2)).await.unwrap();
    rs.record_discarded_completion(OplogIndex::from_u64(2), marker_idx);
    rs.set_replay_target(marker_idx)
        .await
        .expect("growing the target over the recorded marker must be idempotent");

    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::CompletedButDiscarded {
            end_idx,
            marker_idx,
            response,
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(3));
            assert_eq!(marker_idx, OplogIndex::from_u64(4));
            assert!(response.is_some());
        }
        other => panic!("expected CompletedButDiscarded, got {other:?}"),
    }
}

#[test]
async fn drain_retains_unclaimed_start_for_its_owner() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(A=2→4), End(B=3→5)] — draining the awaited terminals
    // while only A is claimed must step over the still-unclaimed Start(B) *without* consuming it
    // as its own: B is retained (with its End attached once reached) for the owner that claims it
    // later, and A's End is drained to A. The drain never parks on B, because B's owner may need
    // the Store the draining task holds.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(2, 42),
        end_for(3, 43),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_a.start_idx(), OplogIndex::from_u64(2));
    assert!(!rs.has_unclaimed_retained_starts());

    rs.drain_awaited_terminals().await.unwrap();
    {
        let internal = rs.cursor.state.lock().await;
        assert!(
            !internal.starts.is_pending(OplogIndex::from_u64(2)),
            "drain must resolve A across the unclaimed Start(B)"
        );
        assert!(
            internal
                .starts
                .get_retained(&OplogIndex::from_u64(3))
                .is_some(),
            "Start(B) must be retained for its owner"
        );
    }
    assert!(rs.has_unclaimed_retained_starts());
    assert!(
        rs.last_replayed_index() >= OplogIndex::from_u64(4),
        "drain must advance past the retained Start(B) to A's End"
    );
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }

    rs.exhaust_cursor_replay_prefix().await.unwrap();
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));
    assert!(rs.has_unclaimed_retained_starts());

    // B's owner arrives later (guest re-execution reaches its call): the claim adopts the
    // retained Start instead of erroring or claiming something else, and resolves with the End
    // attached while it was retained.
    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));
    assert!(!rs.has_unclaimed_retained_starts());
    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(5)),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn hints_behind_a_retained_start_are_published_when_its_owner_claims_it() {
    // [RecoverySucceeded, Start(A=2), End(A=2→3), Start(B=4), End(B=4→5), CardDerived(6), Start(C=7)] — A's
    // drain steps over B (retained, End attached) and the CardDerived hint that B's owner
    // recorded right after its End. The hint's replay event is a side effect of B's durable
    // call: publishing it while B is merely retained would let the guest's later authority
    // boundary apply the card before B's owner re-claims the Start and reads the derivation,
    // so it stays deferred on the retained Start until the owner claims it.
    let derived_card = stored_test_card(CardId::new());
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        start_now(),
        end_for(4, 43),
        OplogEntry::CardDerived {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            card: Box::new(derived_card.clone()),
            wallet_generation: 0,
            transfer_id: None,
        },
        start_now(),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_a.start_idx(), OplogIndex::from_u64(2));

    rs.drain_awaited_terminals().await.unwrap();
    {
        let internal = rs.cursor.state.lock().await;
        let retained_b = internal
            .starts
            .get_retained(&OplogIndex::from_u64(4))
            .expect("Start(B) must be retained for its owner");
        assert_eq!(
            retained_b
                .terminal
                .as_ref()
                .map(|(terminal_idx, _)| *terminal_idx),
            Some(OplogIndex::from_u64(5))
        );
        assert_eq!(
            retained_b
                .deferred_events
                .iter()
                .map(|(idx, _)| *idx)
                .collect::<Vec<_>>(),
            vec![OplogIndex::from_u64(6)],
            "the CardDerived hint behind B's End is deferred on the retained Start"
        );
        assert!(
            internal
                .starts
                .get_retained(&OplogIndex::from_u64(7))
                .is_some(),
            "the drain retains Start(C) after skipping the hint"
        );
    }
    assert!(
        rs.last_replayed_index() >= OplogIndex::from_u64(6),
        "the drain must have committed past the hint"
    );
    assert_eq!(
        rs.pending_card_derivation(derived_card.card_id()).await,
        None,
        "a retained Start's hint must not be observable before its owner claims it"
    );
    assert!(rs.take_new_replay_events().is_empty());
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(3)),
        other => panic!("expected Completed, got {other:?}"),
    }

    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(4));
    assert_eq!(
        rs.pending_card_derivation(derived_card.card_id()).await,
        Some((derived_card.clone(), 0)),
        "claiming B publishes the deferred hint for its owner"
    );
    assert_eq!(
        rs.take_new_replay_events(),
        vec![ReplayEvent::CardDerived {
            card: derived_card,
            wallet_generation: 0,
        }]
    );
    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(5)),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn hints_behind_a_released_retained_start_are_published_at_live_invocation_end() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(B=3→4), CardDerived(5), End(A=2→6)] — B and the hint
    // behind its End are retained by A's await and B is never claimed. Releasing the closed
    // retained Start at the live invocation end must still publish the deferred hint: the card
    // derivation is recorded history and the next authority boundary has to observe it.
    let derived_card = stored_test_card(CardId::new());
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(3, 43),
        OplogEntry::CardDerived {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            card: Box::new(derived_card.clone()),
            wallet_generation: 0,
            transfer_id: None,
        },
        end_for(2, 42),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(6)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(rs.has_unclaimed_retained_starts());
    assert_eq!(
        rs.pending_card_derivation(derived_card.card_id()).await,
        None
    );
    rs.exhaust_cursor_replay_prefix().await.unwrap();
    assert_eq!(
        rs.pending_card_derivation(derived_card.card_id()).await,
        None,
        "exhaust_replay_prefix keeps retained Starts and their deferred hints"
    );

    rs.release_retained_starts_at_live_invocation_end(None)
        .await
        .unwrap();
    assert!(!rs.has_unclaimed_retained_starts());
    assert_eq!(
        rs.pending_card_derivation(derived_card.card_id()).await,
        Some((derived_card, 0)),
        "releasing the retained Start publishes its deferred hint"
    );
}

#[test]
async fn retained_start_claim_rejects_mismatched_identity() {
    // [RecoverySucceeded, Start(A=2 now), Start(B=3 now), End(A=2→4), End(B=3→5), Start(C=6 resolution)] —
    // after A's
    // drain retained B, a claim with a *different* identity must not adopt the retained Start:
    // ownership is validated at claim time, so the mismatched claim falls through to the cursor
    // head (C) exactly as if B had never been retained.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(2, 42),
        end_for(3, 43),
        start_resolution(),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(rs.has_unclaimed_retained_starts());

    let handle_c = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockResolution,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(
        handle_c.start_idx(),
        OplogIndex::from_u64(6),
        "a mismatched identity must not adopt the retained Start(B)"
    );
    assert!(rs.has_unclaimed_retained_starts());

    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));
    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(5)),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
#[test_r::timeout("10s")]
async fn mismatched_invocation_rejects_before_later_delivery_but_waits_for_earlier_delivery() {
    for (earlier_delivery, retain_conflict) in [(false, false), (true, false), (false, true)] {
        let id = test_invocation_id(7);
        let mut recorded = start_now();
        if let OplogEntry::Start { invocation_id, .. } = &mut recorded {
            *invocation_id = Some(id);
        }
        let entries = if retain_conflict {
            vec![
                OplogEntry::RecoverySucceeded {
                    timestamp: Timestamp::now_utc(),
                },
                unpinned_invocation_started(),
                with_invocation_id(start_now(), 2, 1),
                recorded,
                end_for(3, 42),
                end_for(4, 43),
                delivered_for(4),
            ]
        } else if earlier_delivery {
            vec![
                OplogEntry::RecoverySucceeded {
                    timestamp: Timestamp::now_utc(),
                },
                unpinned_invocation_started(),
                with_invocation_id(start_now(), 2, 1),
                end_for(3, 42),
                delivered_for(3),
                recorded,
                with_invocation_id(start_resolution(), 2, 2),
                end_for(7, 44),
                end_for(6, 43),
                delivered_for(6),
            ]
        } else {
            vec![
                OplogEntry::RecoverySucceeded {
                    timestamp: Timestamp::now_utc(),
                },
                unpinned_invocation_started(),
                recorded,
                end_for(3, 43),
                delivered_for(3),
            ]
        };
        let rs = replay_state_over(entries).await;
        enter_invocation(&rs).await;
        if retain_conflict {
            let first = claim_anchored(&rs, 2, 1).await;
            rs.await_resolution(first).await.unwrap();
            assert!(rs.has_unclaimed_retained_starts());
        }
        let wrong = StartClaim::unowned(
            &HostFunctionName::WallClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .with_invocation_id(Some(id));
        let mut claim = Box::pin(async { rs.claim_start_or_replay_end(wrong).await.map(|_| ()) });
        if earlier_delivery {
            assert_pending(
                &mut claim,
                "an earlier guest delivery still gates the claim",
            )
            .await;
            let first = claim_anchored(&rs, 2, 1).await;
            rs.await_resolution(first).await.unwrap();
            rs.await_completion_delivery(OplogIndex::from_u64(3), OplogIndex::from_u64(5), None)
                .await
                .unwrap()
                .acknowledge();
            let sibling = claimed(
                &rs,
                StartClaim::unowned(
                    &HostFunctionName::MonotonicClockResolution,
                    &DurableFunctionType::ReadLocal,
                )
                .with_invocation_id(Some(test_invocation_id(2))),
            )
            .await;
            rs.await_resolution(sibling).await.unwrap();
            assert!(rs.has_unclaimed_retained_starts());
        }
        let error = tokio::time::timeout(Duration::from_secs(2), claim)
            .await
            .expect("a conflicting call before the next delivery must fail, not wait")
            .expect_err("changed call identity must be rejected");
        assert!(matches!(
            error,
            WorkerExecutorError::UnexpectedOplogEntry { .. }
        ));
    }
}

/// A call that the recorded invocation did not make has no `Start` with its invocation id. A
/// delivery boundary after the invocation's terminal (a `Finished` or a local `Failed`) must not
/// gate it: the invocation can only end after the guest returns, so a wait would never end. A
/// delivery boundary of the invocation itself still gates the claim until it is delivered.
#[test]
#[test_r::timeout("10s")]
async fn call_without_recorded_start_is_not_gated_by_a_delivery_of_a_later_invocation() {
    let failed = OplogEntry::agent_invocation_failed(
        None,
        replayed_invocation_id(),
        AgentError::InternalError("method gave up".into()),
        OplogIndex::from_u64(2),
        false,
    );
    for terminal in [invocation_finished(), failed] {
        let rs = replay_state_over(vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            terminal,
            invocation_started_for(other_invocation_id(), unpinned_wallet_pin()),
            anchored_start(4, 0),
            end_for(5, 42),
            delivered_for(5),
            invocation_finished_for(other_invocation_id()),
        ])
        .await;
        enter_invocation(&rs).await;
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            rs.claim_start_or_replay_end(anchored_claim(2, 0)),
        )
        .await
        .expect("a call the invocation did not make must diverge, not wait")
        .map(|_| ())
        .expect_err("a call without a recorded Start must be rejected");
        assert!(matches!(
            error,
            WorkerExecutorError::UnexpectedOplogEntry { .. }
        ));
    }

    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        anchored_start(2, 0),
        end_for(3, 42),
        delivered_for(3),
        invocation_finished(),
    ])
    .await;
    enter_invocation(&rs).await;
    let extra = StartClaim::unowned(
        &HostFunctionName::MonotonicClockResolution,
        &DurableFunctionType::ReadLocal,
    )
    .with_invocation_id(Some(test_invocation_id(1)));
    let mut claim = Box::pin(async { rs.claim_start_or_replay_end(extra).await.map(|_| ()) });
    assert_pending(
        &mut claim,
        "a delivery of the current invocation still gates the claim",
    )
    .await;
    let first = claim_anchored(&rs, 2, 0).await;
    rs.await_resolution(first).await.unwrap();
    rs.await_completion_delivery(OplogIndex::from_u64(3), OplogIndex::from_u64(5), None)
        .await
        .unwrap()
        .acknowledge();
    let error = tokio::time::timeout(Duration::from_secs(2), claim)
        .await
        .expect("after the delivery, the call must diverge, not wait")
        .expect_err("a call without a recorded Start must be rejected");
    assert!(matches!(
        error,
        WorkerExecutorError::UnexpectedOplogEntry { .. }
    ));
}

/// The bound of a call without a recorded `Start` is the terminal of its own invocation, not the
/// first terminal of any overlapping invocation. B finishes before A's delivery, and A's own
/// positional entry is at the head, so a bound at B's terminal would reject A's call before A's
/// delivery instead of waiting for it.
#[test]
#[test_r::timeout("10s")]
async fn call_without_recorded_start_waits_for_its_delivery_after_an_overlapping_terminal() {
    let rs = overlapping_replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        anchored_start(2, 0),
        end_for(4, 42),
        invocation_remove_retry_policy(2, 1),
        invocation_finished_for(other_invocation_id()),
        delivered_for(4),
        invocation_finished(),
    ])
    .await;
    let anchor_a = start_open_invocation(&rs).await;
    start_open_invocation(&rs).await;
    let first = claim_anchored(&rs, 2, 0).await;
    rs.await_resolution(first).await.unwrap();

    let extra = StartClaim::unowned(
        &HostFunctionName::MonotonicClockResolution,
        &DurableFunctionType::ReadLocal,
    )
    .with_invocation_id(Some(test_invocation_id(2)));
    let mut claim = Box::pin(async { rs.claim_start_or_replay_end(extra).await.map(|_| ()) });
    assert_pending(
        &mut claim,
        "A's delivery after B's terminal still gates A's call",
    )
    .await;

    let crate::durable_host::PositionalRead::Entry(index, _) =
        positional_read_of(&rs, anchor_a).await.unwrap()
    else {
        panic!("A reads its own retry-policy change");
    };
    assert_eq!(index, OplogIndex::from_u64(6));
    let (index, _) = read_open_anchor_terminal(&rs, other_invocation_id())
        .await
        .unwrap()
        .expect("B's terminal is recorded");
    assert_eq!(index, OplogIndex::from_u64(7));
    assert_pending(&mut claim, "A's call before A's delivery").await;
    rs.await_completion_delivery(OplogIndex::from_u64(4), OplogIndex::from_u64(8), None)
        .await
        .unwrap()
        .acknowledge();
    let error = tokio::time::timeout(Duration::from_secs(2), claim)
        .await
        .expect("after A's delivery, the call must diverge, not wait")
        .expect_err("a call without a recorded Start must be rejected");
    assert!(matches!(
        error,
        WorkerExecutorError::UnexpectedOplogEntry { .. }
    ));
}

#[test]
#[test_r::timeout("10s")]
async fn same_invocation_sibling_does_not_hide_a_matching_start_after_delivery() {
    for retain_sibling in [false, true] {
        let id = test_invocation_id(7);
        let mut sibling = start_resolution();
        let mut matching = start_now();
        for entry in [&mut sibling, &mut matching] {
            if let OplogEntry::Start { invocation_id, .. } = entry {
                *invocation_id = Some(id);
            }
        }
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            unpinned_invocation_started(),
            sibling,
            end_for(3, 41),
            with_invocation_id(start_now(), 2, 8),
            end_for(5, 42),
            delivered_for(5),
            matching,
            end_for(8, 43),
            delivered_for(8),
        ])
        .await;
        enter_invocation(&rs).await;
        let claim = StartClaim::unowned(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .with_invocation_id(Some(id));
        let mut matching = Box::pin(rs.claim_start_or_replay_end(claim));
        if !retain_sibling {
            assert!(
                tokio::time::timeout(Duration::from_millis(50), matching.as_mut())
                    .await
                    .is_err(),
                "a same-id sibling must not bypass the delivery"
            );
        }
        let control = claim_anchored(&rs, 2, 8).await;
        assert_eq!(control.start_idx(), OplogIndex::from_u64(5));
        rs.await_resolution(control).await.unwrap();
        assert!(rs.has_unclaimed_retained_starts());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), matching.as_mut())
                .await
                .is_err(),
            "a retained sibling must not reject a later full match"
        );
        rs.await_completion_delivery(OplogIndex::from_u64(5), OplogIndex::from_u64(7), None)
            .await
            .unwrap()
            .acknowledge();
        let ReplayStartClaimOutcome::Claimed { handle, .. } = matching.await.unwrap() else {
            panic!("the matching Start must be claimed");
        };
        assert_eq!(handle.start_idx(), OplogIndex::from_u64(8));
        rs.await_resolution(handle).await.unwrap();
        let ReplayStartClaimOutcome::Claimed { handle, .. } = rs
            .claim_start_or_replay_end(
                StartClaim::unowned(
                    &HostFunctionName::MonotonicClockResolution,
                    &DurableFunctionType::ReadLocal,
                )
                .with_invocation_id(Some(id)),
            )
            .await
            .unwrap()
        else {
            panic!("the sibling must remain claimable");
        };
        assert_eq!(handle.start_idx(), OplogIndex::from_u64(3));
        rs.await_resolution(handle).await.unwrap();
    }
}

#[test]
async fn retained_invocation_identity_is_checked_before_live_continuation() {
    let invocation_id = DurableInvocationId {
        anchor: OplogIndex::from_u64(2),
        ordinal: 1,
    };
    let correct = StartClaim::unowned(
        &HostFunctionName::MonotonicClockNow,
        &DurableFunctionType::ReadLocal,
    )
    .with_invocation_id(Some(invocation_id));
    for exhausted in [false, true] {
        for store_live in [false, true] {
            let mut retained = start_now();
            if let OplogEntry::Start {
                invocation_id: id, ..
            } = &mut retained
            {
                *id = Some(invocation_id);
            }
            let mut entries = vec![
                OplogEntry::RecoverySucceeded {
                    timestamp: Timestamp::now_utc(),
                },
                unpinned_invocation_started(),
                with_invocation_id(start_now(), 2, 3),
                retained,
                end_for(3, 42),
                end_for(4, 43),
            ];
            if !exhausted {
                entries.push(remove_retry_policy());
            }
            let rs = replay_state_over(entries).await;
            enter_invocation(&rs).await;
            let first = claim_anchored(&rs, 2, 3).await;
            rs.await_resolution(first).await.unwrap();
            assert_eq!(rs.at_replay_tail(), exhausted);
            let position = rs.last_replayed_index();

            for wrong in [
                StartClaim::unowned(
                    &HostFunctionName::MonotonicClockResolution,
                    &DurableFunctionType::ReadLocal,
                ),
                StartClaim::unowned(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadRemote,
                ),
                StartClaim::owned(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                    OplogIndex::INITIAL,
                ),
                StartClaim::unowned(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .with_observational_owner(Some(OplogIndex::INITIAL)),
            ] {
                let result = rs
                    .claim_start_for_store(
                        wrong.with_invocation_id(Some(invocation_id)),
                        store_live,
                    )
                    .await;
                assert!(
                    matches!(
                        result,
                        Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
                    ),
                    "mismatched retained identity must fail: exhausted={exhausted}, store_live={store_live}"
                );
                assert_eq!(rs.last_replayed_index(), position);
            }

            if exhausted || store_live {
                let new_call = correct
                    .clone()
                    .with_invocation_id(Some(DurableInvocationId {
                        ordinal: 2,
                        ..invocation_id
                    }));
                assert!(matches!(
                    rs.claim_start_for_store(new_call, store_live)
                        .await
                        .unwrap(),
                    ReplayStartClaimOutcome::ReplayEnded
                        | ReplayStartClaimOutcome::StoreAlreadyLive
                ));
                assert!(rs.has_unclaimed_retained_starts());
            }
            let ReplayStartClaimOutcome::Claimed { handle, .. } = rs
                .claim_start_for_store(correct.clone(), store_live)
                .await
                .unwrap()
            else {
                panic!("the original identity must still claim its retained Start");
            };
            assert_eq!(handle.start_idx(), OplogIndex::from_u64(4));
            assert!(matches!(rs.await_resolution(handle).await.unwrap(),
                Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(6)));
        }
    }
}

#[test]
async fn retained_start_counts_are_published_per_quota_class() {
    // [RecoverySucceeded, Start(A=2 now), Start(B=3 p3 http send), Start(C=4 rpc invoke),
    //  Start(B2=5 p3 http send), Start(D=6 resolution), End(A=2→7), End(B=3→8),
    //  End(C=4→9), End(B2=5→10), End(D=6→11)] — resolving A
    // commits past B, C, B2 and D, retaining all four. Only a call charged to the same quota as a
    // retained Start may still be its late owner: B keeps HTTP-charged calls unfresh, C keeps
    // RPC-charged calls unfresh, and D (charged to no quota) suppresses neither. Adopting the
    // last retained Start in a class clears that class while the others stay published.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_named(HostFunctionName::P3HttpClientSend),
        start_named(HostFunctionName::GolemRpcWasmRpcTrigger),
        start_named(HostFunctionName::P3HttpClientSend),
        start_resolution(),
        end_for(2, 42),
        end_for(3, 43),
        end_for(4, 44),
        end_for(5, 45),
        end_for(6, 46),
    ])
    .await;
    assert!(!rs.retains_unclaimed_start_charged_to(QuotaClass::Http));
    assert!(!rs.retains_unclaimed_start_charged_to(QuotaClass::Rpc));

    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(7)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(rs.has_unclaimed_retained_starts());
    assert!(rs.retains_unclaimed_start_charged_to(QuotaClass::Http));
    assert!(rs.retains_unclaimed_start_charged_to(QuotaClass::Rpc));

    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::P3HttpClientSend,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));
    assert!(
        rs.retains_unclaimed_start_charged_to(QuotaClass::Http),
        "adopting one HTTP-charged Start must not clear the other HTTP Start's charge"
    );
    assert!(
        rs.retains_unclaimed_start_charged_to(QuotaClass::Rpc),
        "a retained RPC-charged Start is unaffected by an HTTP adoption"
    );
    assert!(rs.has_unclaimed_retained_starts());

    let handle_b2 = rs
        .claim_concurrent_start(
            &HostFunctionName::P3HttpClientSend,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b2.start_idx(), OplogIndex::from_u64(5));
    assert!(!rs.retains_unclaimed_start_charged_to(QuotaClass::Http));
    assert!(rs.retains_unclaimed_start_charged_to(QuotaClass::Rpc));

    let handle_c = rs
        .claim_concurrent_start(
            &HostFunctionName::GolemRpcWasmRpcTrigger,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_c.start_idx(), OplogIndex::from_u64(4));
    assert!(!rs.retains_unclaimed_start_charged_to(QuotaClass::Rpc));
    assert!(
        rs.has_unclaimed_retained_starts(),
        "the retained Start charged to no quota still keeps admission on the claim path"
    );

    let handle_d = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockResolution,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_d.start_idx(), OplogIndex::from_u64(6));
    assert!(!rs.has_unclaimed_retained_starts());
    for (handle, end) in [
        (handle_b, 8),
        (handle_b2, 10),
        (handle_c, 9),
        (handle_d, 11),
    ] {
        match rs.await_resolution(handle).await.unwrap() {
            Resolution::Completed { end_idx, .. } => {
                assert_eq!(end_idx, OplogIndex::from_u64(end))
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }
}

#[test]
async fn retained_start_without_terminal_resolves_incomplete_at_live_switch() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(A=2→4)] — B's End was never recorded. Draining A's End
    // retains B; when B's owner claims it, the claim registers an ordinary awaiter that reaches
    // the replay tail and resolves as Incomplete instead of hanging or fabricating a result.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(2, 42),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(rs.has_unclaimed_retained_starts());

    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));
    assert!(!rs.has_unclaimed_retained_starts());
    match rs.await_resolution_outcome(handle_b).await.unwrap() {
        ResolutionOutcome::Incomplete => {}
        other => panic!("expected Incomplete, got {other:?}"),
    }
}

#[test]
async fn positional_marker_read_retains_unclaimed_start_instead_of_consuming_it() {
    // [RecoverySucceeded, Start(B=2), RemoveRetryPolicy(3), End(B=2→4)] — a positional reader looking for the
    // retry-policy marker reaches the unclaimed durable-call Start(B) first. It must neither be
    // handed that Start (kind/ownership mismatch) nor park on it: the Start is retained for its
    // owner and the reader receives the marker at index 3.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        remove_retry_policy(),
        end_for(2, 42),
    ])
    .await;

    let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(3));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
    assert!(rs.has_unclaimed_retained_starts());

    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(2));
    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(!rs.has_unclaimed_retained_starts());
}

#[test]
async fn positional_marker_read_still_rejects_wrong_kind_at_head() {
    // [RecoverySucceeded, RemoveRetryPolicy(2), RemoveRetryPolicy(3)] — retention only applies to durable-call
    // Starts. A conditional positional reader expecting the *end* marker while the *begin* marker
    // is at the head must still see the mismatch (no entry, cursor untouched), never skip the
    // marker; the unconditional reader then receives the begin marker itself.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        remove_retry_policy(),
        remove_other_retry_policy(),
    ])
    .await;
    let probe = rs
        .try_get_oplog_entry(|entry| matches!(entry, OplogEntry::RemoveRetryPolicy { name, .. } if name == "other-policy"))
        .await
        .unwrap();
    assert!(
        probe.is_none(),
        "a non-Start kind mismatch must not be skipped"
    );
    assert!(!rs.has_unclaimed_retained_starts());
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(1));

    let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(2));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
}

#[test]
async fn store_live_claim_adopts_retained_start_or_reports_store_already_live() {
    // [RecoverySucceeded, Start(A=2 now), Start(B=3 now), End(A=2→4), End(B=3→5), RemoveRetryPolicy(6),
    // Start(C=7 resolution), End(C=7→8)] — A's awaiter retained B (and attached B's End) and
    // stopped at the positional RemoveRetryPolicy(6), so the shared cursor is still short of the target. A
    // Store that already continued live locally still takes the replay admission path while
    // unclaimed retained Starts exist: its claim for B's identity adopts the retained Start
    // (never appending a duplicate), whereas a claim for an identity nobody retained is reported
    // as `StoreAlreadyLive` — a new live call of that Store — instead of strict divergence, and
    // must not steal the unclaimed Start(C) behind the marker.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(2, 42),
        end_for(3, 43),
        remove_retry_policy(),
        start_resolution(),
        end_for(7, 47),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(rs.has_unclaimed_retained_starts());
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));

    match rs
        .claim_start_for_store(
            StartClaim::unowned(
                &HostFunctionName::WallClockNow,
                &DurableFunctionType::ReadLocal,
            ),
            true,
        )
        .await
        .unwrap()
    {
        ReplayStartClaimOutcome::StoreAlreadyLive => {}
        ReplayStartClaimOutcome::Claimed { handle, .. } => {
            panic!(
                "a live Store must not claim an unrelated Start at {}",
                handle.start_idx()
            )
        }
        ReplayStartClaimOutcome::ReplayEnded | ReplayStartClaimOutcome::DeletedRegion { .. } => {
            panic!("expected StoreAlreadyLive")
        }
    }
    assert!(rs.has_unclaimed_retained_starts());

    match rs
        .claim_start_for_store(
            StartClaim::unowned(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            ),
            true,
        )
        .await
        .unwrap()
    {
        ReplayStartClaimOutcome::Claimed { handle, .. } => {
            assert_eq!(handle.start_idx(), OplogIndex::from_u64(3));
            match rs.await_resolution(handle).await.unwrap() {
                Resolution::Completed { end_idx, .. } => {
                    assert_eq!(end_idx, OplogIndex::from_u64(5))
                }
                other => panic!("expected Completed, got {other:?}"),
            }
        }
        _ => panic!("a live Store must adopt its retained Start"),
    }
    assert!(!rs.has_unclaimed_retained_starts());

    // Start(C) is not retained (the awaiter stopped at the marker before it), so a live Store's
    // claim for C's identity finds it by scan-ahead behind the unconsumed positional RemoveRetryPolicy(6)
    // rather than reporting a new live call.
    match rs
        .claim_start_for_store(
            StartClaim::unowned(
                &HostFunctionName::MonotonicClockResolution,
                &DurableFunctionType::ReadLocal,
            ),
            true,
        )
        .await
        .unwrap()
    {
        ReplayStartClaimOutcome::Claimed { handle, .. } => {
            assert_eq!(
                handle.start_idx(),
                OplogIndex::from_u64(7),
                "an unclaimed matching Start behind a positional marker is claimed by scan-ahead"
            );
        }
        ReplayStartClaimOutcome::StoreAlreadyLive => {
            panic!("a matching unclaimed Start ahead of the cursor must be claimed, not skipped")
        }
        ReplayStartClaimOutcome::ReplayEnded | ReplayStartClaimOutcome::DeletedRegion { .. } => {
            panic!("expected Claimed")
        }
    }
}

#[test]
async fn store_already_live_claim_reports_replay_ended_once_the_cursor_reaches_the_target() {
    // [RecoverySucceeded, Start(A=2 now), Start(B=3 now), End(A=2→4), End(B=3→5), Start(C=6 resolution),
    // End(C=6→7)] — nothing positional stands between A's End and the target, so A's awaiter
    // drains to the target, retaining B and C with their Ends attached. The shared cursor is then
    // exhausted while retained Starts are still unclaimed: a live Store's claim for an identity
    // nobody retained reports `ReplayEnded` (the consumer's replay-to-live is idempotent for a
    // Store that already continued live), and the retained Starts stay for their owners' claims.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(2, 42),
        end_for(3, 43),
        start_resolution(),
        end_for(6, 46),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(rs.at_replay_tail());
    assert!(rs.has_unclaimed_retained_starts());

    match rs
        .claim_start_for_store(
            StartClaim::unowned(
                &HostFunctionName::WallClockNow,
                &DurableFunctionType::ReadLocal,
            ),
            true,
        )
        .await
        .unwrap()
    {
        ReplayStartClaimOutcome::ReplayEnded => {}
        ReplayStartClaimOutcome::Claimed { handle, .. } => {
            panic!(
                "a live Store must not claim an unrelated Start at {}",
                handle.start_idx()
            )
        }
        ReplayStartClaimOutcome::StoreAlreadyLive
        | ReplayStartClaimOutcome::DeletedRegion { .. } => {
            panic!("expected ReplayEnded")
        }
    }
    assert!(rs.has_unclaimed_retained_starts());

    for (name, start, end) in [
        (HostFunctionName::MonotonicClockNow, 3, 5),
        (HostFunctionName::MonotonicClockResolution, 6, 7),
    ] {
        match rs
            .claim_start_for_store(
                StartClaim::unowned(&name, &DurableFunctionType::ReadLocal),
                true,
            )
            .await
            .unwrap()
        {
            ReplayStartClaimOutcome::Claimed { handle, .. } => {
                assert_eq!(handle.start_idx(), OplogIndex::from_u64(start));
                match rs.await_resolution(handle).await.unwrap() {
                    Resolution::Completed { end_idx, .. } => {
                        assert_eq!(end_idx, OplogIndex::from_u64(end))
                    }
                    other => panic!("expected Completed, got {other:?}"),
                }
            }
            _ => panic!("a live Store must adopt its retained Start at {start}"),
        }
    }
    assert!(!rs.has_unclaimed_retained_starts());
}

#[test]
async fn claim_of_a_call_cancelled_before_delivery_drains_its_host_internal_calls() {
    // [RecoverySucceeded, Start(wait=2), Start(read=3 ← 2), <read terminal>, <wait terminal>]. A wait that
    // makes host-internal calls and was cancelled before it delivered anything parks at its
    // `Cancelled` and never makes the read again, so its claim drains the read's records. A
    // completed wait replays the read itself, and a call that makes no host-internal calls
    // drains nothing.
    let cases = [
        // (read closed, wait cancelled/completed/incomplete, host-internal calls,
        // completed-tool abandonment, read left unclaimed)
        (true, Some(true), true, false, false),
        (false, Some(true), true, false, false),
        (true, Some(true), false, false, true),
        (true, Some(false), true, false, true),
        (true, Some(false), true, true, true),
        (true, None, true, false, true),
        (true, None, true, true, false),
        (false, None, true, true, false),
        (true, None, false, true, true),
    ];
    for (read_closed, wait_cancelled, makes_calls, abandoned, read_left) in cases {
        let host_internal_calls = if makes_calls {
            HostInternalCalls::ClaimedAfterResolution
        } else {
            HostInternalCalls::None
        };
        let mut entries = vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_now(),
            owned_start_now(2),
        ];
        if read_closed {
            entries.push(end_for(3, 43));
        }
        if let Some(cancelled) = wait_cancelled {
            entries.push(if cancelled {
                cancelled_for(2)
            } else {
                end_for(2, 42)
            });
        }
        let rs = replay_state_over(entries).await;
        let claim = StartClaim::unowned(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .with_host_internal_calls(host_internal_calls)
        .with_abandoned_host_internal_calls(abandoned);
        let ReplayStartClaimOutcome::Claimed { handle: wait, .. } =
            rs.claim_start_for_store(claim, false).await.unwrap()
        else {
            panic!("expected the wait's Start to be claimed");
        };
        assert_eq!(wait.start_idx(), OplogIndex::from_u64(2));
        match rs.await_resolution_outcome(wait).await.unwrap() {
            ResolutionOutcome::Resolved(Resolution::Cancelled { partial: None, .. }) => {
                assert_eq!(wait_cancelled, Some(true))
            }
            ResolutionOutcome::Resolved(Resolution::Completed { .. }) => {
                assert_eq!(wait_cancelled, Some(false))
            }
            ResolutionOutcome::Incomplete => assert_eq!(wait_cancelled, None),
            other => panic!("unexpected resolution {other:?}"),
        }
        assert_eq!(
            rs.has_unclaimed_retained_starts(),
            read_left,
            "read closed: {read_closed}, wait cancelled: {wait_cancelled:?}, \
             host-internal calls: {makes_calls}, abandoned: {abandoned}"
        );
    }
}

#[test]
async fn closed_retained_starts_are_released_at_live_invocation_end() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(B=3→4), End(A=2→5)] — A's await commits past B's Start
    // (retained) and End (attached to it) before resolving at 5, and B is never claimed before
    // the invocation finishes live. B is closed history, so releasing at the live invocation end
    // clears the retained set (later durable calls take the plain live path) and a late claim now
    // sees the replay tail rather than a stale retained Start.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_named(HostFunctionName::P3HttpClientSend),
        end_for(3, 43),
        end_for(2, 42),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(5)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(rs.has_unclaimed_retained_starts());
    assert!(rs.retains_unclaimed_start_charged_to(QuotaClass::Http));
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));
    rs.exhaust_cursor_replay_prefix().await.unwrap();
    assert!(
        rs.has_unclaimed_retained_starts(),
        "exhaust_replay_prefix keeps retained Starts"
    );
    assert!(rs.retains_unclaimed_start_charged_to(QuotaClass::Http));

    rs.release_retained_starts_at_live_invocation_end(None)
        .await
        .unwrap();
    assert!(!rs.has_unclaimed_retained_starts());
    assert!(!rs.retains_unclaimed_start_charged_to(QuotaClass::Http));
    let err = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap_err();
    let divergence = divergence_of(&err);
    assert_eq!(divergence.oplog_index, OplogIndex::from_u64(6), "{err}");
    assert_eq!(divergence.expected, ReplayStep::end_of_history());
    assert_eq!(
        host_call_of(&divergence.actual).function_name,
        HostFunctionName::MonotonicClockNow.to_string()
    );
}

#[test]
async fn unclosed_retained_starts_are_rejected_at_live_invocation_end() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(A=2→4)] — B is retained by A's await, never claimed,
    // and has no terminal in history. Finishing the live invocation would append
    // `AgentInvocationFinished` after an unclosed Start, which the next reconstruction's
    // boundary read rejects; the release must therefore fail now instead of warning, and must
    // leave the retained Start in place.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(2, 42),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    rs.exhaust_cursor_replay_prefix().await.unwrap();
    assert!(rs.has_unclaimed_retained_starts());

    let err = rs
        .release_retained_starts_at_live_invocation_end(None)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("unclosed unclaimed retained Start(s) at 3"),
        "unexpected error: {err}"
    );
    assert!(
        rs.has_unclaimed_retained_starts(),
        "a rejected release must not drop the retained Start"
    );
}

#[test]
async fn retained_terminals_the_cursor_clamped_past_are_found_at_live_invocation_end() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(A=2→4), RemoveRetryPolicy=5, End(B=3→6)]: A's resolution stops the
    // drain at 4 because the RemoveRetryPolicy at 5 is neither an awaited terminal nor a retainable Start.
    // Switching to live then clamps the head to 6 without committing past B's End, so it is not
    // attached to the retained Start. The release must still recognise B as closed history by
    // reading the recorded prefix rather than rejecting it as unclosed.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(2, 42),
        remove_retry_policy(),
        end_for(3, 43),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(4));
    rs.exhaust_cursor_replay_prefix().await.unwrap();
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(6));
    assert!(rs.has_unclaimed_retained_starts());

    rs.release_retained_starts_at_live_invocation_end(None)
        .await
        .unwrap();
    assert!(!rs.has_unclaimed_retained_starts());
}

#[test]
async fn shrinking_replay_target_prunes_hidden_retained_starts() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(A=2→4), End(B=3→5)] — after B (idx 3) is retained with
    // its End (idx 5) attached, shrinking the target to 4 must detach the now hidden End while
    // keeping the visible Start; shrinking to 2 must drop the hidden Start altogether.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_named(HostFunctionName::P3HttpClientSend),
        end_for(2, 42),
        end_for(3, 43),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    rs.drain_awaited_terminals().await.unwrap();
    {
        let internal = rs.cursor.state.lock().await;
        let retained = internal
            .starts
            .get_retained(&OplogIndex::from_u64(3))
            .expect("Start(B) retained");
        assert_eq!(
            retained.terminal.as_ref().map(|(idx, _)| *idx),
            Some(OplogIndex::from_u64(5))
        );
    }
    assert!(rs.retains_unclaimed_start_charged_to(QuotaClass::Http));

    rs.set_replay_target(OplogIndex::from_u64(4)).await.unwrap();
    {
        let internal = rs.cursor.state.lock().await;
        let retained = internal
            .starts
            .get_retained(&OplogIndex::from_u64(3))
            .expect("Start(B) still visible");
        assert!(retained.terminal.is_none(), "hidden End must be detached");
    }
    assert!(rs.has_unclaimed_retained_starts());
    assert!(rs.retains_unclaimed_start_charged_to(QuotaClass::Http));

    rs.set_replay_target(OplogIndex::from_u64(2)).await.unwrap();
    assert!(!rs.has_unclaimed_retained_starts());
    assert!(!rs.retains_unclaimed_start_charged_to(QuotaClass::Http));
}

#[test]
async fn retained_start_publishes_the_non_hint_position_only_when_claimed() {
    // [RecoverySucceeded, Start(E=2), Start(B=3 ← 2), End(B=3→4)] — after E is claimed the drain retains the
    // body's unscoped call B together with its End. Physically the cursor is at 4, but the body
    // has not consumed B yet: its `begin_function` must still observe 2, the oplog tip the live
    // run saw before appending Start(B), so that a key derived from that position is stable
    // across the restart. Claiming B publishes the withheld position.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        owned_start_now(2),
        end_for(3, 43),
    ])
    .await;
    let entity = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(entity.start_idx(), OplogIndex::from_u64(2));
    assert_eq!(rs.last_replayed_non_hint_index(), OplogIndex::from_u64(2));

    rs.drain_awaited_terminals().await.unwrap();
    {
        let internal = rs.cursor.state.lock().await;
        let retained = internal
            .starts
            .get_retained(&OplogIndex::from_u64(3))
            .expect("Start(B) retained");
        assert_eq!(
            retained.terminal.as_ref().map(|(idx, _)| *idx),
            Some(OplogIndex::from_u64(4))
        );
    }
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(4));
    assert_eq!(
        rs.last_replayed_non_hint_index(),
        OplogIndex::from_u64(2),
        "a retained Start and its attached End must not publish the non-hint position"
    );

    let body_call = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    assert_eq!(body_call.start_idx(), OplogIndex::from_u64(3));
    assert_eq!(
        rs.last_replayed_non_hint_index(),
        OplogIndex::from_u64(4),
        "claiming the retained Start publishes it together with its attached End"
    );
    match rs.await_resolution(body_call).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected B to complete, got {other:?}"),
    }
    let _ = entity;
}

#[test]
async fn retained_incomplete_start_publishes_its_own_index_when_claimed() {
    // [RecoverySucceeded, Start(E=2), Start(B=3 ← 2)] — the incomplete tail variant: retaining B keeps the
    // position at 2; the owner's claim publishes 3 and then finds the call incomplete.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        owned_start_now(2),
    ])
    .await;
    let entity = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.drain_awaited_terminals().await.unwrap();
    assert!(rs.has_unclaimed_retained_starts());
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(3));
    assert_eq!(rs.last_replayed_non_hint_index(), OplogIndex::from_u64(2));

    let body_call = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    assert_eq!(body_call.start_idx(), OplogIndex::from_u64(3));
    assert_eq!(rs.last_replayed_non_hint_index(), OplogIndex::from_u64(3));
    assert!(matches!(
        rs.await_resolution_outcome(body_call).await.unwrap(),
        ResolutionOutcome::Incomplete
    ));
    let _ = entity;
}

#[test]
async fn drain_parks_on_positional_marker() {
    // [RecoverySucceeded, Start(A=2), RemoveRetryPolicy(3), End(A=2→4)] — draining parks on the scope marker a
    // positional reader owns; A resolves once that marker has been consumed.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        remove_retry_policy(),
        end_for(2, 42),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    rs.drain_awaited_terminals().await.unwrap();
    {
        let internal = rs.cursor.state.lock().await;
        assert!(internal.starts.is_pending(OplogIndex::from_u64(2)));
    }
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(2));

    // The positional reader consumes the marker, after which awaiting A drains its End.
    let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(3));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn drain_parks_on_unawaited_end() {
    // [RecoverySucceeded, Start(A=2), End(scope=99→3), End(A=2→4)] — End(99) is a scope End nobody awaits (its
    // Start was consumed positionally). Draining must park on it and leave it for the positional
    // reader instead of consuming it on A's behalf.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(99, 7),
        end_for(2, 42),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();

    rs.drain_awaited_terminals().await.unwrap();
    {
        let internal = rs.cursor.state.lock().await;
        assert!(
            internal.starts.is_pending(OplogIndex::from_u64(2)),
            "drain must not resolve A across an unawaited End"
        );
    }
    assert_eq!(
        rs.last_replayed_index(),
        OplogIndex::from_u64(2),
        "drain must not consume the unawaited scope End"
    );

    // The positional scope reader consumes its own End, after which A's End resolves.
    let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(3));
    assert!(matches!(entry, OplogEntry::End { .. }));

    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn interleaved_calls_resolve_out_of_order() {
    // [RecoverySucceeded, Start(A), Start(B), End(B=3), End(A=2)] — completion order (B then A) differs from
    // claim order (A then B). Each call resolves by its own start index, not by position.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(3, 43),
        end_for(2, 42),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_a.start_idx(), OplogIndex::from_u64(2));
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));

    // End(B) at index 4 resolves B; End(A) at index 5 resolves A.
    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(5)),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn await_resolves_across_unclaimed_sibling_start() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(A=2→4), End(B=3→5)] — A is claimed and awaited *before*
    // B is claimed. The awaiter must not suspend on the still-unclaimed Start(B): B's owner may be
    // a task that needs the Store the awaiter holds, so parking would deadlock. Instead the
    // awaiter retains B for its owner, drains its own End and resolves without any other task
    // touching the cursor.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(2, 42),
        end_for(3, 43),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_a.start_idx(), OplogIndex::from_u64(2));

    match tokio::time::timeout(Duration::from_secs(5), rs.await_resolution(handle_a))
        .await
        .expect("awaiting A must resolve across the unclaimed Start(B) instead of parking on it")
        .unwrap()
    {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(rs.has_unclaimed_retained_starts());

    // B's owner claims later and receives the End attached while B was retained.
    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));
    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(5)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(!rs.has_unclaimed_retained_starts());
}

#[test]
async fn speculative_read_does_not_publish_live_cursor() {
    // [RecoverySucceeded, RemoveRetryPolicy(2)] — replay_target = 2. A speculative read of the last entry must
    // NOT make the cursor observably reach the replay target while the read is still
    // rollbackable: the predicate (run after the read) must still see `at_replay_tail() == false`. This
    // is the regression guard for "publish only committed cursor state" — a transient live cursor
    // would let a concurrent awaiter falsely conclude end-of-replay.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        remove_retry_policy(),
    ])
    .await;
    assert!(!rs.at_replay_tail());

    let observed_live = std::cell::Cell::new(None);
    let probe = rs
        .try_get_oplog_entry(|_entry| {
            observed_live.set(Some(rs.at_replay_tail()));
            false
        })
        .await
        .unwrap();

    assert!(probe.is_none());
    assert_eq!(
        observed_live.get(),
        Some(false),
        "cursor must not be observably advanced to live while the read is still speculative"
    );
    assert_eq!(
        rs.last_replayed_index(),
        OplogIndex::from_u64(1),
        "a rolled-back probe must leave the committed cursor unchanged"
    );
    assert!(!rs.at_replay_tail());
}

#[test]
async fn probe_past_lone_unclaimed_start_retains_it_and_reaches_the_tail() {
    // [RecoverySucceeded, Start(A=2)] — replay_target = 2. A predicate probe that reaches an unclaimed `Start`
    // evaluates its predicate against the not-yet-advanced cursor, then commits past the `Start`
    // and retains it: the cursor is live for positional purposes, but the retained `Start` keeps
    // the durable-call view of the Store in replay until its owner claims it (and finds it
    // incomplete at the tail).
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
    ])
    .await;

    let observed_live = std::cell::Cell::new(None);
    let probe = rs
        .try_get_oplog_entry(|_entry| {
            observed_live.set(Some(rs.at_replay_tail()));
            false
        })
        .await
        .unwrap();

    assert!(probe.is_none());
    assert_eq!(observed_live.get(), Some(false));
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(2));
    assert!(rs.at_replay_tail());
    assert!(rs.has_unclaimed_retained_starts());

    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle.start_idx(), OplogIndex::from_u64(2));
    assert!(!rs.has_unclaimed_retained_starts());
    assert!(matches!(
        rs.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Incomplete
    ));
}

#[test]
async fn positional_reader_drains_awaited_terminal_before_marker() {
    // [RecoverySucceeded, Start(A=2), Start(B=3), End(B=3→4), RemoveRetryPolicy(5), End(A=2→6)] — both A and B
    // are claimed; a positional read for the retry-policy marker must first auto-drain B's End
    // (idx 4) to B's awaiter and only then return the marker (idx 5). It must never steal/return
    // End(B) positionally.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(3, 43),
        remove_retry_policy(),
        end_for(2, 42),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_a.start_idx(), OplogIndex::from_u64(2));
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));

    let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(5));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));

    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(4)),
        other => panic!("expected Completed, got {other:?}"),
    }
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(6)),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn overlap_layout_with_scope_end_behind_awaited_sibling() {
    // The headline overlap layout:
    //   [RecoverySucceeded, Start(A=2), Start(scope S=3), Start(B=4), End(B=4→5), End(scope S=3→6), End(A=2→7)]
    // A is claimed and awaited first, but its End sits last; in between are a durable scope (S,
    // claimed by its scope owner) and a fully overlapping sibling call B. This proves: A's awaiter
    // retains the scope Start and B's Start (never consuming or parking on them), attaches their
    // Ends, and resolves; the scope owner and B then adopt their retained Starts with the attached
    // terminals, in any order.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        batched_scope_start(),
        start_now(),
        end_for(4, 44),
        batched_scope_end(3),
        end_for(2, 42),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_a.start_idx(), OplogIndex::from_u64(2));

    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(7)),
        other => panic!("expected Completed, got {other:?}"),
    }
    {
        let internal = rs.cursor.state.lock().await;
        for idx in [3, 4] {
            let retained = internal
                .starts
                .get_retained(&OplogIndex::from_u64(idx))
                .unwrap_or_else(|| panic!("Start at {idx} must be retained"));
            assert!(
                retained.terminal.is_some(),
                "the End of retained Start {idx} must be attached"
            );
        }
    }

    // The scope owner claims S through the scope claim (retained-first), in oplog order before B
    // although B's End was recorded first.
    let (scope_idx, scope_handle) = rs
        .claim_scope_start(
            &HostFunctionName::Custom("<scope:batched-write>".to_string()),
            &DurableFunctionType::WriteRemote,
            None,
        )
        .await
        .unwrap();
    assert_eq!(scope_idx, OplogIndex::from_u64(3));
    match rs.await_resolution(scope_handle).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(6)),
        other => panic!("expected Completed, got {other:?}"),
    }

    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(4));
    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(5)),
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(!rs.has_unclaimed_retained_starts());
}

#[test]
async fn awaiter_reaching_tail_across_retained_start_is_incomplete() {
    // [RecoverySucceeded, Start(A=2), Start(B=3)] — A is claimed and awaited but B is never claimed. The
    // awaiter retains B and reaches the replay tail without A's End: it resolves Incomplete
    // (rather than sleeping on the unclaimed Start(B) until exhaust_replay_prefix) and drops its
    // registration; B stays retained for a late owner.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
    ])
    .await;
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let start_idx = handle_a.start_idx();

    match rs.await_resolution_outcome(handle_a).await.unwrap() {
        ResolutionOutcome::Incomplete => {}
        other => panic!("expected Incomplete, got {other:?}"),
    }
    {
        let internal = rs.cursor.state.lock().await;
        assert!(
            !internal.starts.is_pending(start_idx),
            "an Incomplete resolution must unregister the awaiter"
        );
        assert!(
            internal
                .starts
                .get_retained(&OplogIndex::from_u64(3))
                .is_some()
        );
    }
    assert!(rs.has_unclaimed_retained_starts());

    // exhaust_replay_prefix keeps the retained Start: the late owner still adopts it and, lacking a
    // terminal, is Incomplete as well.
    rs.exhaust_cursor_replay_prefix().await.unwrap();
    assert!(rs.has_unclaimed_retained_starts());
    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(3));
    assert!(!rs.has_unclaimed_retained_starts());
    match rs.await_resolution_outcome(handle_b).await.unwrap() {
        ResolutionOutcome::Incomplete => {}
        other => panic!("expected Incomplete, got {other:?}"),
    }
}

#[test]
async fn reconstruction_claim_is_barrier_visible_when_atomic_claim_returns() {
    let parent = OplogIndex::from_u64(2);
    let start = rejected_tool_reconstruction_start(parent);
    let replay = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        start,
        end_for(3, 1),
    ])
    .await;
    enter_invocation(&replay).await;
    let handle = claim_rejected_tool_reconstruction(&replay, parent).await;
    let claim_state = replay.cursor.reconstruction_claims.clone();
    let start_index = handle.start_idx();

    assert_eq!(claim_state.active_fences(), HashSet::from([start_index]));
    assert_eq!(claim_state.active_bodies(), HashSet::from([start_index]));
    let wait = claim_state.wait_for_fences();
    tokio::pin!(wait);
    assert!(
        futures::poll!(wait.as_mut()).is_pending(),
        "the primary barrier must see the reconstruction before claim returns"
    );

    drop(handle);
    wait.await;
    assert!(claim_state.active_fences().is_empty());
    assert!(claim_state.active_bodies().is_empty());
}

#[test]
async fn incomplete_reconstruction_resolution_removes_only_its_fence() {
    let parent = OplogIndex::from_u64(2);
    let start = rejected_tool_reconstruction_start(parent);
    let replay = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        start,
    ])
    .await;
    enter_invocation(&replay).await;
    let mut handle = claim_rejected_tool_reconstruction(&replay, parent).await;
    let start_index = handle.start_idx();
    let mut reconstruction = handle
        .take_historical_reconstruction()
        .expect("reconstruction guard");
    let claim_state = replay.cursor.reconstruction_claims.clone();

    replay.exhaust_cursor_replay_prefix().await.unwrap();
    assert!(claim_state.active_fences().is_empty());
    assert_eq!(claim_state.active_bodies(), HashSet::from([start_index]));
    assert!(matches!(
        replay.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Incomplete
    ));

    reconstruction.body_settled();
    drop(reconstruction);
    assert!(claim_state.active_bodies().is_empty());
}

#[test]
async fn consumed_reconstruction_terminal_blocks_until_body_validation() {
    let parent = OplogIndex::from_u64(2);
    let start = rejected_tool_reconstruction_start(parent);
    let replay = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        start,
        end_for(3, 1),
    ])
    .await;
    enter_invocation(&replay).await;
    let mut handle = claim_rejected_tool_reconstruction(&replay, parent).await;
    let start_index = handle.start_idx();
    let mut reconstruction = handle
        .take_historical_reconstruction()
        .expect("reconstruction guard");
    let claim_state = replay.cursor.reconstruction_claims.clone();

    assert!(matches!(
        replay.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));
    replay.exhaust_cursor_replay_prefix().await.unwrap();
    reconstruction.body_settled();
    assert_eq!(claim_state.active_fences(), HashSet::from([start_index]));
    assert!(claim_state.active_bodies().is_empty());
    let wait = claim_state.wait_for_fences();
    tokio::pin!(wait);
    assert!(
        futures::poll!(wait.as_mut()).is_pending(),
        "terminal consumption must not release the validation fence"
    );

    drop(reconstruction);
    wait.await;
    assert!(claim_state.active_fences().is_empty());
}

#[test]
async fn replay_generation_install_check_rejects_leaked_fence_or_body() {
    let parent = OplogIndex::from_u64(2);
    let start = rejected_tool_reconstruction_start(parent);
    let replay = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        start,
        end_for(3, 1),
    ])
    .await;
    enter_invocation(&replay).await;
    let mut handle = claim_rejected_tool_reconstruction(&replay, parent).await;
    let mut reconstruction = handle
        .take_historical_reconstruction()
        .expect("reconstruction guard");

    assert!(replay.ensure_reconstruction_claims_empty().is_err());
    reconstruction.body_settled();
    assert!(
        replay.ensure_reconstruction_claims_empty().is_err(),
        "a consumed body cannot hide its still-unvalidated fence"
    );
    drop(reconstruction);
    replay.ensure_reconstruction_claims_empty().unwrap();
    drop(handle);

    let start = rejected_tool_reconstruction_start(parent);
    let replay = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        start,
    ])
    .await;
    enter_invocation(&replay).await;
    let mut handle = claim_rejected_tool_reconstruction(&replay, parent).await;
    let mut reconstruction = handle
        .take_historical_reconstruction()
        .expect("reconstruction guard");
    replay.exhaust_cursor_replay_prefix().await.unwrap();
    assert!(
        replay.ensure_reconstruction_claims_empty().is_err(),
        "an incomplete claim's active body must still reject generation replacement"
    );
    reconstruction.body_settled();
    drop(reconstruction);
    replay.ensure_reconstruction_claims_empty().unwrap();
    drop(handle);
}

#[test]
#[test_r::timeout("10s")]
async fn cancelled_resolution_settles_reconstruction_after_owned_cursor_cleanup() {
    let parent = OplogIndex::from_u64(2);
    let start = rejected_tool_reconstruction_start(parent);
    let (replay, oplog) = replay_state_and_oplog_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        start,
        remove_retry_policy(),
        end_for(3, 1),
        remove_retry_policy(),
    ])
    .await;
    enter_invocation(&replay).await;
    let handle = claim_rejected_tool_reconstruction(&replay, parent).await;
    let start_index = handle.start_idx();
    assert!(!handle.resolution_ready());
    let claims = replay.cursor.reconstruction_claims.clone();
    let gate = replay.cursor.advance_gate.clone().lock_owned().await;
    let mut resolution = Box::pin(replay.await_resolution_outcome(handle));
    assert!(futures::poll!(resolution.as_mut()).is_pending());
    drop(resolution);

    assert_eq!(claims.active_bodies(), HashSet::from([start_index]));
    assert_eq!(claims.active_fences(), HashSet::from([start_index]));
    assert!(replay.ensure_reconstruction_claims_empty().is_err());
    let mut cleanup = Box::pin(async {
        replay.fence_owned_cursor_ops().await.unwrap();
        claims.wait_for_fences().await;
    });
    assert_pending(&mut cleanup, "cleanup while the advance gate remains held").await;
    drop(gate);
    cleanup.await;

    assert!(claims.active_bodies().is_empty());
    replay.ensure_reconstruction_claims_empty().unwrap();
    assert_eq!(replay.last_replayed_index(), start_index);
    {
        let state = replay.cursor.state.lock().await;
        assert!(!state.starts.is_awaited(start_index));
        assert!(
            state
                .starts
                .owns_terminal(start_index, OplogIndex::from_u64(5))
        );
    }
    // The same admission check used by OwnerExecution now permits a fresh replay generation.
    let replacement = test_replay_state(
        replay.cursor.owned_agent_id.clone(),
        oplog,
        DeletedRegions::default(),
        None,
    )
    .await
    .unwrap();
    enter_invocation(&replacement).await;
    let handle = claim_rejected_tool_reconstruction(&replacement, parent).await;
    assert_eq!(handle.start_idx(), start_index);
    drop(handle);
    replacement.ensure_reconstruction_claims_empty().unwrap();
    replay.ensure_reconstruction_claims_empty().unwrap();
}

#[test]
async fn completed_entity_body_detects_unconsumed_owned_start_at_cursor_head() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        end_for(3, 41),
        end_for(2, 42),
    ])
    .await;
    let outer = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(outer.start_idx(), OplogIndex::from_u64(2));

    assert_eq!(
        rs.unconsumed_scope_head(
            OplogIndex::from_u64(2),
            HashSet::from([OplogIndex::from_u64(3)]),
        )
        .await
        .unwrap(),
        None,
        "a nested reconstructed entity body remains able to claim its own Start"
    );
    assert_eq!(
        rs.unconsumed_scope_head(OplogIndex::from_u64(2), HashSet::new())
            .await
            .unwrap(),
        Some(OplogIndex::from_u64(3)),
        "once no nested body can consume the owned Start, it is structural divergence"
    );
}

#[test]
async fn completed_entity_body_uses_explicit_owner_for_anchored_remove_retry_policy() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        anchored_remove_retry_policy(3),
        end_for(3, 41),
        end_for(2, 42),
    ])
    .await;
    let outer = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let child = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    drop(child);
    drop(outer);

    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(3));
    assert_eq!(
        rs.unconsumed_scope_head(
            OplogIndex::from_u64(2),
            HashSet::from([OplogIndex::from_u64(3)]),
        )
        .await
        .unwrap(),
        None,
        "the active nested entity body can still consume its explicitly anchored RemoveRetryPolicy"
    );
    assert_eq!(
        rs.unconsumed_scope_head(OplogIndex::from_u64(2), HashSet::new())
            .await
            .unwrap(),
        Some(OplogIndex::from_u64(4)),
        "once the owner settles without a live resolver, the anchored RemoveRetryPolicy is divergence"
    );
    assert_eq!(
        rs.unconsumed_scope_head(
            OplogIndex::from_u64(2),
            HashSet::from([OplogIndex::from_u64(99)]),
        )
        .await
        .unwrap(),
        Some(OplogIndex::from_u64(4)),
        "an unrelated active entity body must not mask the divergence"
    );
}

#[test]
fn scope_entry_owner_prefers_error_entity_anchor_over_retry_group() {
    let error = anchored_error(2, 3);

    assert_eq!(
        cursor::scope_entry_owner(OplogIndex::from_u64(4), &error),
        Some(OplogIndex::from_u64(2)),
        "the explicit entity owner must take precedence over retry_from"
    );
}

#[test]
async fn deferred_anchored_error_is_not_structural_divergence() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        remove_retry_policy(),
        end_for(2, 42),
        delivered_for(2),
        anchored_error(2, 3),
    ])
    .await;
    let root = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(root).await.unwrap();
    let (begin_idx, begin) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(begin_idx, OplogIndex::from_u64(3));
    assert!(matches!(begin, OplogEntry::RemoveRetryPolicy { .. }));
    rs.drain_awaited_terminals().await.unwrap();
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(4));
    assert_eq!(
        rs.unconsumed_scope_head(OplogIndex::from_u64(2), HashSet::new())
            .await
            .unwrap(),
        Some(OplogIndex::from_u64(5)),
        "CompletionDelivered remains a non-skippable delivery barrier"
    );

    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(5), None)
        .await
        .unwrap();
    assert_eq!(
        rs.last_replayed_index(),
        OplogIndex::from_u64(5),
        "the anchored Error must remain exposed at the head until delivery is acknowledged"
    );
    assert_eq!(
        rs.unconsumed_scope_head(OplogIndex::from_u64(2), HashSet::new())
            .await
            .unwrap(),
        None,
        "a deferred auto-skippable Error hint is not structural divergence"
    );
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));
    barrier.acknowledge();
}

#[test]
async fn deferred_root_error_ignores_live_retry_from_descendant() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        end_for(2, 42),
        delivered_for(2),
        anchored_error(2, 3),
    ])
    .await;
    let root = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let descendant = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    rs.await_resolution(root).await.unwrap();
    rs.drain_awaited_terminals().await.unwrap();
    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(2), OplogIndex::from_u64(5), None)
        .await
        .unwrap();
    {
        let internal = rs.cursor.state.lock().await;
        assert!(
            internal.starts.is_awaited(OplogIndex::from_u64(3)),
            "the retry_from descendant must still have a live awaiter"
        );
    }
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));
    assert_eq!(
        rs.unconsumed_scope_head(OplogIndex::from_u64(2), HashSet::new())
            .await
            .unwrap(),
        None,
        "the deferred Error remains non-divergent after its explicit root owner settles"
    );
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));
    barrier.acknowledge();
    drop(descendant);
}

#[test]
async fn completed_entity_body_waits_for_active_owner_of_retried_transaction_begin() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        remove_retry_policy(),
        OplogEntry::begin_remote_transaction(
            golem_common::model::TransactionId::new("retried".to_string()),
            OplogIndex::from_u64(3),
        ),
        end_for(3, 41),
        end_for(2, 42),
    ])
    .await;
    let _outer = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let _child = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();

    let (index, _) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(index, OplogIndex::from_u64(4));
    assert_eq!(
        rs.unconsumed_scope_head(
            OplogIndex::from_u64(2),
            HashSet::from([OplogIndex::from_u64(3)]),
        )
        .await
        .unwrap(),
        None,
        "a retried transaction Begin belongs to its original scope Start even when it is not adjacent"
    );
}

#[test]
async fn completed_entity_body_does_not_reject_auto_drainable_dropped_call_terminal() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        cancelled_for(3),
        end_for(2, 42),
    ])
    .await;
    let outer = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let dropped_child = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    drop(dropped_child);

    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(3));
    assert_eq!(
        rs.unconsumed_scope_head(OplogIndex::from_u64(2), HashSet::new())
            .await
            .unwrap(),
        None,
        "a pending terminal with a dropped receiver remains auto-drainable"
    );

    rs.drain_awaited_terminals().await.unwrap();
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));
    match rs.await_resolution(outer).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(5)),
        other => panic!("expected completed outer call, got {other:?}"),
    }
}

#[test]
async fn visible_terminal_scan_crosses_multiple_chunks() {
    let mut entries = vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
    ];
    entries.extend(
        std::iter::repeat_with(|| OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        })
        .take(CHUNK_SIZE as usize + 1),
    );
    entries.push(end_for(2, 42));
    let rs = replay_state_over(entries).await;

    assert!(
        rs.has_visible_terminal(OplogIndex::from_u64(2))
            .await
            .unwrap(),
        "entity execution mode classification must scan through the complete replay prefix"
    );
}

#[test]
async fn visible_scope_descendant_distinguishes_owned_work_from_siblings() {
    let only_sibling = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_now(),
        end_for(3, 41),
    ])
    .await;
    assert!(
        !only_sibling
            .has_visible_scope_descendant(OplogIndex::from_u64(2))
            .await
            .unwrap(),
        "a later sibling must not be mistaken for historical entity-body work"
    );

    let (owned_child, oplog) = replay_state_and_oplog_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        end_for(3, 41),
    ])
    .await;
    let reads = oplog.reads.lock().unwrap().clone();
    assert!(
        owned_child
            .has_visible_scope_descendant(OplogIndex::from_u64(2))
            .await
            .unwrap(),
        "a nested Start proves the historical entity body began execution"
    );
    assert_eq!(*oplog.reads.lock().unwrap(), reads);

    let owned_session_read = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        guest_consumer_observation_of(0, 2),
    ])
    .await;
    assert!(
        owned_session_read
            .has_visible_scope_descendant(OplogIndex::from_u64(2))
            .await
            .unwrap(),
        "a guest session-input read attributed to the body proves it began execution"
    );

    let unowned_session_read = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        consumer_observation(0, true, false),
    ])
    .await;
    assert!(
        !unowned_session_read
            .has_visible_scope_descendant(OplogIndex::from_u64(2))
            .await
            .unwrap(),
        "a guest session-input read of the invocation itself is not entity-body work"
    );
}

fn log_entry() -> OplogEntry {
    OplogEntry::Log {
        timestamp: Timestamp::now_utc(),
        invocation: None,
        parent_start_index: None,
        level: LogLevel::Info,
        context: "ctx".to_string(),
        message: "msg".to_string(),
        trace_context: None,
    }
}

/// Sequential positional replay reads each oplog entry from the oplog once. Committing an entry
/// peeks at the entry behind it to skip trailing hints; the peeked non-hint entry must stay in
/// the prefetch buffer, otherwise every commit discards the prefetched chunk and reads it again.
#[test]
async fn sequential_replay_reads_each_oplog_entry_once() {
    // The first entry is consumed when the replay state is built; the rest alternate hint and
    // non-hint entries so that every commit skips forward over a trailing hint.
    let mut entries = vec![OplogEntry::RecoverySucceeded {
        timestamp: Timestamp::now_utc(),
    }];
    for _ in 0..8 {
        entries.push(remove_retry_policy());
        entries.push(log_entry());
        entries.push(remove_retry_policy());
    }
    let expected: Vec<OplogIndex> = entries
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, entry)| !entry.is_hint())
        .map(|(position, _)| OplogIndex::from_u64(position as u64 + 1))
        .collect();
    let (rs, oplog) = replay_state_and_oplog_over(entries).await;
    // Building the replay state prefetched every remaining entry in one chunk.
    oplog.reads.lock().unwrap().clear();

    let mut read_indices = Vec::new();
    while rs.has_replay_remaining() {
        let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
        assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
        read_indices.push(idx);
    }
    assert_eq!(read_indices, expected);

    let reads = oplog.reads.lock().unwrap().clone();
    assert!(
        reads.is_empty(),
        "replay re-read already prefetched entries: {reads:?}"
    );
}

/// When replay reaches the target via a skipped-region jump (`get_out_of_skipped_region` jumps
/// the cursor to the region end, which is the target) rather than by consuming the target entry,
/// the transition to live must still synthesize `ReplayFinished`.
#[test]
async fn replay_finished_emitted_when_skipped_region_reaches_target() {
    // [RecoverySucceeded(1), Start(2), Log(3), Log(4)] with deleted region [3, 4]: consuming the Start at 2
    // jumps the cursor over the deleted tail straight to the target (4).
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        log_entry(),
        log_entry(),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let skipped = DeletedRegions::from_regions([OplogRegion {
        start: OplogIndex::from_u64(3),
        end: OplogIndex::from_u64(4),
    }]);
    let rs = test_replay_state(test_agent_id(), oplog, skipped, None)
        .await
        .expect("failed to build replay state");

    assert!(!rs.at_replay_tail(), "Start at 2 is not yet consumed");
    let ReplayStartClaimOutcome::Claimed { handle, .. } = rs
        .claim_start_or_replay_end(StartClaim::unowned(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ))
        .await
        .unwrap()
    else {
        panic!("Start at 2 must be claimable");
    };
    assert_eq!(handle.start_idx(), OplogIndex::from_u64(2));

    assert!(
        rs.at_replay_tail(),
        "consuming the Start must jump over the deleted tail to the target"
    );
    assert!(matches!(
        rs.publish_primary_live(&replay_linear_memory())
            .await
            .unwrap(),
        ReplayToLiveOutcome::Live { .. }
    ));
    let events = rs.take_new_replay_events();
    let finished = events
        .iter()
        .filter(|e| matches!(e, ReplayEvent::ReplayFinished))
        .count();
    assert_eq!(
        finished, 1,
        "a skipped-region jump to the target must emit exactly one ReplayFinished, got {events:?}"
    );
}

#[test]
async fn a_target_inside_a_skipped_region_defers_the_remaining_wallet_events() {
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        remove_retry_policy(),
        remove_retry_policy(),
        OplogEntry::card_installed(None, None, Box::new(stored_test_card(CardId::new())), 1),
        log_entry(),
        OplogEntry::card_installed(None, None, Box::new(stored_test_card(CardId::new())), 2),
        log_entry(),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let skipped = DeletedRegions::from_regions([OplogRegion::from_range(3..=6)]);
    let rs = test_replay_state(test_agent_id(), oplog, skipped, None)
        .await
        .unwrap();
    rs.set_replay_target(OplogIndex::from_u64(4)).await.unwrap();
    rs.get_oplog_entry(None).await.unwrap();
    let generations = || {
        rs.take_new_replay_events()
            .into_iter()
            .filter_map(|event| match event {
                ReplayEvent::CardInstalled {
                    wallet_generation, ..
                } => Some(wallet_generation),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(rs.at_replay_tail());
    assert_eq!(generations(), vec![1]);
    rs.set_replay_target(OplogIndex::from_u64(6)).await.unwrap();
    assert!(rs.at_replay_tail());
    assert_eq!(generations(), vec![2]);
}

/// Regression guard for the moved transition detection: consuming the target entry directly
/// (the common path) still emits exactly one `ReplayFinished`.
#[test]
async fn replay_finished_emitted_when_target_entry_consumed() {
    // [RecoverySucceeded(1), Start(2), End(3)] — replay becomes live by consuming the End at the target (3).
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
    ])
    .await;
    // Nothing has crossed into live yet (the Start is still pending a claim).
    assert!(rs.take_new_replay_events().is_empty());

    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(handle).await.unwrap();

    assert!(rs.at_replay_tail());
    assert!(matches!(
        rs.publish_primary_live(&replay_linear_memory())
            .await
            .unwrap(),
        ReplayToLiveOutcome::Live { .. }
    ));
    let events = rs.take_new_replay_events();
    let finished = events
        .iter()
        .filter(|e| matches!(e, ReplayEvent::ReplayFinished))
        .count();
    assert_eq!(
        finished, 1,
        "consuming the target entry must emit exactly one ReplayFinished, got {events:?}"
    );
}

/// How a generated concurrent call terminates in the fabricated oplog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallKind {
    /// Recorded an `End` (successful completion).
    Completed,
    /// Recorded a `Cancelled` (dropped before completion).
    Cancelled,
    /// No terminal at all: a committed `Start` whose `End`/`Cancelled` never made it to disk
    /// (the forced-commit / crash window). Replay must report this as `Incomplete`.
    Incomplete,
}

pub fn cancelled_for(start_index: u64) -> OplogEntry {
    OplogEntry::Cancelled {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(start_index),
        partial: None,
        span_finished: None,
        awaited_rpc_binding: None,
    }
}

fn cancelled_with_partial_for(start_index: u64, nanos: u64) -> OplogEntry {
    OplogEntry::Cancelled {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(start_index),
        awaited_rpc_binding: None,
        partial: Some(OplogPayload::Inline(Box::new(
            HostResponse::MonotonicClockTimestamp(HostResponseMonotonicClockTimestamp { nanos }),
        ))),
        span_finished: None,
    }
}

fn remove_other_retry_policy() -> OplogEntry {
    OplogEntry::RemoveRetryPolicy {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: None,
        invocation_id: None,
        name: "other-policy".to_string(),
    }
}

fn pre_commit_remote_transaction(begin_index: u64) -> OplogEntry {
    OplogEntry::PreCommitRemoteTransaction {
        timestamp: Timestamp::now_utc(),
        begin_index: OplogIndex::from_u64(begin_index),
    }
}

fn committed_remote_transaction(begin_index: u64) -> OplogEntry {
    OplogEntry::CommittedRemoteTransaction {
        timestamp: Timestamp::now_utc(),
        begin_index: OplogIndex::from_u64(begin_index),
    }
}

fn transaction_scope_start(parent: Option<u64>) -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: parent.map(OplogIndex::from_u64),
        function_name: HostFunctionName::Custom("<scope:transaction>".to_string()),
        invocation_id: None,
        observational_owner: None,
        request: None,
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    }
}

fn transaction_terminal(
    start: u64,
    outcome: golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal,
) -> OplogEntry {
    OplogEntry::End {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(start),
        response: Some(OplogPayload::Inline(Box::new(
            HostResponse::GolemRdbmsTransactionTerminal(
                golem_common::model::oplog::HostResponseGolemRdbmsTransactionTerminal { outcome },
            ),
        ))),
        forced_commit: true,
        span_finished: None,
        span_attributes: None,
        tool_contract: None,
    }
}

#[test]
#[test_r::timeout("30s")]
async fn transaction_failed_begin_cannot_steal_later_successful_begin() {
    use golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal as Outcome;
    let failed = Outcome::BeginFailed(Err(crate::services::rdbms::RdbmsError::ConnectionFailure(
        "begin refused".to_string(),
    )
    .into()));
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        transaction_scope_start(None),
        transaction_terminal(2, failed.clone()),
        transaction_scope_start(None),
        OplogEntry::begin_remote_transaction(
            golem_common::model::TransactionId::new("successful".to_string()),
            OplogIndex::from_u64(4),
        ),
        transaction_terminal(4, Outcome::Commit(Ok(()))),
    ])
    .await;
    let name = HostFunctionName::Custom("<scope:transaction>".to_string());
    let (first, handle) = rs
        .claim_scope_start(&name, &DurableFunctionType::WriteRemote, None)
        .await
        .unwrap();
    assert_eq!(first, OplogIndex::from_u64(2));
    assert!(
        rs.transaction_marker(first, |e| matches!(
            e,
            OplogEntry::BeginRemoteTransaction { .. }
        ))
        .is_none()
    );
    let Resolution::Completed {
        response: Some(response),
        ..
    } = rs.await_resolution(handle).await.unwrap()
    else {
        panic!("failed begin must resolve its own terminal");
    };
    let HostResponse::GolemRdbmsTransactionTerminal(response) = inline_response(response) else {
        panic!("failed begin must preserve the terminal discriminator");
    };
    assert_eq!(response.outcome, failed);
    let (second, handle) = rs
        .claim_scope_start(&name, &DurableFunctionType::WriteRemote, None)
        .await
        .unwrap();
    assert_eq!(second, OplogIndex::from_u64(4));
    assert!(
        matches!(rs.transaction_marker(second, |e| matches!(e, OplogEntry::BeginRemoteTransaction { .. })), Some(OplogEntry::BeginRemoteTransaction { transaction_id, .. }) if transaction_id.to_string() == "successful")
    );
    rs.await_resolution(handle).await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn transaction_interleaved_markers_resolve_by_owner_without_blocking_scope_ends() {
    use golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal as Outcome;
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        transaction_scope_start(Some(2)),
        transaction_scope_start(Some(2)),
        OplogEntry::begin_remote_transaction(
            golem_common::model::TransactionId::new("a".to_string()),
            OplogIndex::from_u64(3),
        ),
        OplogEntry::begin_remote_transaction(
            golem_common::model::TransactionId::new("b".to_string()),
            OplogIndex::from_u64(4),
        ),
        pre_commit_remote_transaction(3),
        pre_commit_remote_transaction(4),
        committed_remote_transaction(3),
        transaction_terminal(3, Outcome::Commit(Ok(()))),
        committed_remote_transaction(4),
        transaction_terminal(4, Outcome::Commit(Ok(()))),
        end_for(2, 42),
    ])
    .await;
    let root = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let name = HostFunctionName::Custom("<scope:transaction>".to_string());
    let mut scopes = Vec::new();
    for expected in [3, 4] {
        let (owner, handle) = rs
            .claim_scope_start(
                &name,
                &DurableFunctionType::WriteRemote,
                Some(OplogIndex::from_u64(2)),
            )
            .await
            .unwrap();
        assert_eq!(owner, OplogIndex::from_u64(expected));
        assert!(
            rs.transaction_marker(owner, |e| e.is_pre_commit_remote_transaction(owner))
                .is_some()
        );
        assert!(
            rs.transaction_marker(owner, |e| e.is_committed_remote_transaction(owner))
                .is_some()
        );
        assert!(
            rs.transaction_marker(owner, |e| e.is_pre_rollback_remote_transaction(owner))
                .is_none()
        );
        scopes.push(handle);
    }
    // Await B first: A's markers and End must not need a positional reader in A's Store.
    for handle in scopes.into_iter().rev() {
        assert!(matches!(
            rs.await_resolution(handle).await.unwrap(),
            Resolution::Completed { .. }
        ));
    }
    rs.await_resolution(root).await.unwrap();
    assert!(!rs.has_unclaimed_retained_starts());
    // Cutting the replay target hides B's confirmation without hiding A's confirmation.
    rs.set_replay_target(OplogIndex::from_u64(10))
        .await
        .unwrap();
    assert!(
        rs.transaction_marker(OplogIndex::from_u64(4), |e| e
            .is_committed_remote_transaction(OplogIndex::from_u64(4)))
            .is_none()
    );
    rs.set_replay_target(OplogIndex::from_u64(13))
        .await
        .unwrap();
    assert!(
        rs.transaction_marker(OplogIndex::from_u64(3), |e| e
            .is_committed_remote_transaction(OplogIndex::from_u64(3)))
            .is_some()
    );
    assert!(
        rs.transaction_marker(OplogIndex::from_u64(4), |e| e
            .is_committed_remote_transaction(OplogIndex::from_u64(4)))
            .is_some()
    );
}

#[test]
#[test_r::timeout("30s")]
async fn rdbms_incomplete_stream_repair_reconstructs_typed_loss_at_original_start() {
    let scope = OplogIndex::from_u64(2);
    let original = OplogIndex::from_u64(3);
    let function = HostFunctionName::RdbmsMysqlDbConnectionQueryStream;
    let function_type = DurableFunctionType::WriteRemote;
    let (rs, oplog) = replay_state_and_oplog_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        batched_scope_start(),
        OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: Some(scope),
            function_name: function.clone(),
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
                HostRequestNoInput {},
            )))),
            durable_function_type: function_type.clone(),
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        },
    ])
    .await;
    let name = HostFunctionName::Custom("<scope:batched-write>".to_string());
    let (_, scope_handle) = rs
        .claim_scope_start(&name, &DurableFunctionType::WriteRemote, None)
        .await
        .unwrap();
    let handle = rs
        .claim_owned_concurrent_start(&function, &function_type, scope)
        .await
        .unwrap();
    assert_eq!(handle.start_idx(), original);
    assert!(matches!(
        rs.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Incomplete
    ));
    assert!(matches!(
        rs.await_resolution_outcome(scope_handle).await.unwrap(),
        ResolutionOutcome::Incomplete
    ));
    let loss = golem_common::model::oplog::HostResponseGolemRdbmsRequest {
        request: Err(crate::services::rdbms::RdbmsError::ConnectionFailure(
            "Database result stream was lost during reconstruction".to_string(),
        )
        .into()),
    };
    let mut terminal = end_for(3, 0);
    let OplogEntry::End {
        response,
        forced_commit,
        ..
    } = &mut terminal
    else {
        unreachable!()
    };
    *response = Some(OplogPayload::Inline(Box::new(
        HostResponse::GolemRdbmsRequest(loss.clone()),
    )));
    *forced_commit = true;
    oplog.add(terminal).await.unwrap();
    oplog.add(batched_scope_end(2)).await.unwrap();
    let recovered = test_replay_state(
        test_agent_id(),
        oplog.clone(),
        DeletedRegions::default(),
        None,
    )
    .await
    .unwrap();
    let (_, scope_handle) = recovered
        .claim_scope_start(&name, &DurableFunctionType::WriteRemote, None)
        .await
        .unwrap();
    let handle = recovered
        .claim_owned_concurrent_start(&function, &function_type, scope)
        .await
        .unwrap();
    assert_eq!(handle.start_idx(), original);
    let Resolution::Completed {
        response: Some(response),
        ..
    } = recovered.await_resolution(handle).await.unwrap()
    else {
        panic!("stream repair must persist its typed terminal");
    };
    assert_eq!(
        inline_response(response),
        HostResponse::GolemRdbmsRequest(loss)
    );
    recovered.await_resolution(scope_handle).await.unwrap();
    let entries = oplog.entries.lock().unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::Start { .. }))
            .count(),
        2
    );
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, OplogEntry::BeginRemoteTransaction { .. }))
    );
}

/// A non-hint positional retry-policy marker. These are never claimed and never auto-drained; a
/// positional reader must consume them, and an overlapping awaiter parks on them until then.
fn random_positional_marker(rng: &mut rand::rngs::StdRng) -> OplogEntry {
    use rand::Rng;
    match rng.random_range(0..2) {
        0 => remove_retry_policy(),
        _ => remove_other_retry_policy(),
    }
}

/// A generated item in a fabricated overlap layout: either a concurrent call (claimed +
/// awaited) or a durable scope (a request-less `<scope:batched-write>` `Start`/`End` pair claimed
/// by its scope owner through the scope claim and awaited like a call, standing in for a durable
/// scope / rdbms transaction span).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    Call(CallKind),
    Scope,
}

/// The role of a single fabricated oplog entry, aligned by index, so the replay driver knows how
/// to consume each entry as the cursor reaches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Placeholder,
    CallStart(usize),
    CallTerminal(usize),
    ScopeStart(usize),
    ScopeEnd,
    Marker,
    Hint,
}

/// Seam 1 of the concurrent-durability validation plan: a randomized generator over
/// host-call-only oplog layouts. Each case builds
/// `[<placeholder>, Start_1 .. Start_n, <terminals in a random completion order>]` with `Log`
/// hint entries optionally interleaved everywhere, where each call independently completes (`End`), is
/// cancelled (`Cancelled`), or is left incomplete (a committed `Start` with no terminal). It then
/// claims every `Start` and awaits each call's resolution in a random order, asserting that:
///
/// - the k-th positional claim returns the k-th `Start`;
/// - every call resolves to exactly its recorded terminal *by oplog index*, independent of the
///   completion order recorded in the oplog and the order the calls are awaited in (a single
///   await drains all awaited terminals at the cursor head, buffering siblings' outcomes);
/// - an incomplete `Start` reports `Incomplete` rather than erroring or stealing a sibling's
///   terminal;
/// - interleaved hint entries (`Log`) are skipped transparently, whether they land between
///   `Start`s, between a sibling's `Start` and `End`, or among the terminals;
/// - once all calls resolve, replay is live with no awaiter left registered.
///
/// This generalizes the hand-written `n = 2/3` overlap tests above to the full
/// call/completion/await permutation space. Seeds are deterministic so any failure reproduces.
#[test]
async fn concurrent_replay_call_permutation_fuzz() {
    use rand::rngs::StdRng;
    use rand::seq::SliceRandom;
    use rand::{Rng, SeedableRng};

    const CASES: u64 = 2000;

    for seed in 0..CASES {
        let mut rng = StdRng::seed_from_u64(seed);
        let n = rng.random_range(1..=5usize);

        let kinds: Vec<CallKind> = (0..n)
            .map(|_| match rng.random_range(0..3) {
                0 => CallKind::Completed,
                1 => CallKind::Cancelled,
                _ => CallKind::Incomplete,
            })
            .collect();

        // Index 1 is the mandatory placeholder consumed unconditionally at construction (it
        // stands in for the `Create` worker entry), so the first Start is at index 2.
        let mut entries = vec![OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        }];
        let mut start_idx = Vec::with_capacity(n);
        for _ in 0..n {
            if rng.random_bool(0.3) {
                entries.push(log_entry());
            }
            entries.push(start_now());
            start_idx.push(entries.len() as u64);
        }

        // Terminals for the non-incomplete calls, recorded in a random completion order.
        let mut terminal_calls: Vec<usize> = (0..n)
            .filter(|&i| kinds[i] != CallKind::Incomplete)
            .collect();
        terminal_calls.shuffle(&mut rng);

        let mut terminal_oplog_idx: Vec<Option<u64>> = vec![None; n];
        let mut nanos = 0u64;
        for &i in &terminal_calls {
            if rng.random_bool(0.3) {
                entries.push(log_entry());
            }
            let entry = match kinds[i] {
                CallKind::Completed => {
                    nanos += 1;
                    end_for(start_idx[i], nanos)
                }
                CallKind::Cancelled => cancelled_for(start_idx[i]),
                CallKind::Incomplete => unreachable!("incomplete calls have no terminal"),
            };
            entries.push(entry);
            terminal_oplog_idx[i] = Some(entries.len() as u64);
        }
        if rng.random_bool(0.3) {
            entries.push(log_entry());
        }

        let rs = replay_state_over(entries).await;

        // Claim every Start positionally; the k-th claim returns the k-th Start.
        let mut handles: Vec<Option<ReplayCallHandle>> = Vec::with_capacity(n);
        for (i, expected) in start_idx.iter().enumerate() {
            let handle = rs
                .claim_concurrent_start(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .await
                .unwrap_or_else(|e| panic!("seed {seed}: claim {i} failed: {e}"));
            assert_eq!(
                handle.start_idx(),
                OplogIndex::from_u64(*expected),
                "seed {seed}: claim {i} returned the wrong Start"
            );
            handles.push(Some(handle));
        }

        // Await resolutions in a random order; out-of-order awaiting must still resolve each call
        // to its own recorded terminal.
        let mut await_order: Vec<usize> = (0..n).collect();
        await_order.shuffle(&mut rng);
        for i in await_order {
            let handle = handles[i]
                .take()
                .expect("each handle is awaited exactly once");
            let outcome = rs
                .await_resolution_outcome(handle)
                .await
                .unwrap_or_else(|e| panic!("seed {seed}: await {i} failed: {e}"));
            match (kinds[i], outcome) {
                (
                    CallKind::Completed,
                    ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. }),
                ) => {
                    assert_eq!(
                        end_idx,
                        OplogIndex::from_u64(terminal_oplog_idx[i].unwrap()),
                        "seed {seed}: call {i} resolved to the wrong End index"
                    );
                }
                (
                    CallKind::Cancelled,
                    ResolutionOutcome::Resolved(Resolution::Cancelled { cancelled_idx, .. }),
                ) => {
                    assert_eq!(
                        cancelled_idx,
                        OplogIndex::from_u64(terminal_oplog_idx[i].unwrap()),
                        "seed {seed}: call {i} resolved to the wrong Cancelled index"
                    );
                }
                (CallKind::Incomplete, ResolutionOutcome::Incomplete) => {}
                (kind, other) => {
                    panic!("seed {seed}: call {i} (kind {kind:?}) resolved unexpectedly: {other:?}")
                }
            }
        }

        assert!(
            rs.at_replay_tail(),
            "seed {seed}: replay did not reach live after all calls resolved"
        );
        let internal = rs.cursor.state.lock().await;
        for (i, &si) in start_idx.iter().enumerate() {
            assert!(
                !internal.starts.is_pending(OplogIndex::from_u64(si)),
                "seed {seed}: call {i} left a registered awaiter"
            );
        }
    }
}

/// Seam 1, full layout space: a randomized generator over fabricated overlap layouts that mix
/// concurrent calls (completed / cancelled / incomplete) with durable **scopes** (request-less
/// `Start`/`End` pairs claimed by their scope owner and awaited like calls) and non-hint
/// positional **markers** (retry-policy boundaries), all
/// freely interleaved with `Log` hints, so that a sibling's scope `End` or a marker can land
/// between another call's `Start` and `End` — the headline overlap layout generalized.
///
/// Each call's and scope's resolution is awaited on its **own concurrently-suspended task**
/// (`tokio::spawn`), mirroring the production model where the worker drives the replay cursor
/// (claims + positional reads) while several call futures are suspended; this is what exercises
/// the genuine suspend/resume path (`await_resolution_outcome` parking on a positional blocker
/// and resuming on cursor progress), not just the auto-drain-at-head path. A single driver walks
/// the oplog left-to-right, claiming call and scope `Start`s, positionally reading markers, and
/// leaving terminals to be auto-drained. It asserts that:
///
/// - each claim / positional read returns exactly the entry at the expected oplog index,
///   independent of how the suspended awaiter tasks are scheduled (auto-drains only ever consume
///   awaited terminals, never a positional entry a reader owns; an awaiter that walks past a
///   sibling's not-yet-claimed `Start` retains it for that sibling's later claim);
/// - every call and scope resolves to exactly its recorded terminal (`End`/`Cancelled` by
///   index) or, for a committed `Start` with no terminal, `Incomplete`;
/// - replay ends live with no awaiter left registered.
///
/// Only final per-call outcomes and positional indices are asserted, both of which are
/// timing-independent, so the test is deterministic despite the concurrent tasks. Seeds are
/// fixed, so any failure reproduces.
#[test]
async fn concurrent_replay_overlap_with_scopes_and_markers_fuzz() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    const CASES: u64 = 1000;

    for seed in 0..CASES {
        let mut rng = StdRng::seed_from_u64(seed);
        let num_items = rng.random_range(1..=5usize);

        let items: Vec<ItemKind> = (0..num_items)
            .map(|_| match rng.random_range(0..4) {
                0 => ItemKind::Call(CallKind::Completed),
                1 => ItemKind::Call(CallKind::Cancelled),
                2 => ItemKind::Call(CallKind::Incomplete),
                _ => ItemKind::Scope,
            })
            .collect();

        let is_incomplete = |i: usize| matches!(items[i], ItemKind::Call(CallKind::Incomplete));

        // Build a valid random interleaving: each item's Start precedes its End; incomplete
        // calls have no End; scopes and completed/cancelled calls do. Markers and hints are
        // sprinkled in from a budget so they can land between any sibling's Start and End.
        let mut entries = vec![OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        }];
        let mut roles = vec![Role::Placeholder];
        let mut start_idx = vec![0u64; num_items];
        let mut terminal_idx = vec![None; num_items];
        let mut opened = vec![false; num_items];
        let mut closed = vec![false; num_items];
        let mut markers_left = rng.random_range(0..=4u32);
        let mut hints_left = rng.random_range(0..=3u32);
        let mut nanos = 0u64;

        loop {
            let can_open: Vec<usize> = (0..num_items).filter(|&i| !opened[i]).collect();
            let can_close: Vec<usize> = (0..num_items)
                .filter(|&i| opened[i] && !closed[i] && !is_incomplete(i))
                .collect();

            #[derive(Clone, Copy)]
            enum Cat {
                Open,
                Close,
                Marker,
                Hint,
            }
            let mut cats = Vec::new();
            if !can_open.is_empty() {
                cats.push(Cat::Open);
            }
            if !can_close.is_empty() {
                cats.push(Cat::Close);
            }
            if markers_left > 0 {
                cats.push(Cat::Marker);
            }
            if hints_left > 0 {
                cats.push(Cat::Hint);
            }
            if cats.is_empty() {
                break;
            }

            match cats[rng.random_range(0..cats.len())] {
                Cat::Open => {
                    let item = can_open[rng.random_range(0..can_open.len())];
                    let (entry, role) = match items[item] {
                        ItemKind::Call(_) => (start_now(), Role::CallStart(item)),
                        ItemKind::Scope => (batched_scope_start(), Role::ScopeStart(item)),
                    };
                    entries.push(entry);
                    start_idx[item] = entries.len() as u64;
                    opened[item] = true;
                    roles.push(role);
                }
                Cat::Close => {
                    let item = can_close[rng.random_range(0..can_close.len())];
                    let si = start_idx[item];
                    let (entry, role) = match items[item] {
                        ItemKind::Call(CallKind::Completed) => {
                            nanos += 1;
                            (end_for(si, nanos), Role::CallTerminal(item))
                        }
                        ItemKind::Call(CallKind::Cancelled) => {
                            (cancelled_for(si), Role::CallTerminal(item))
                        }
                        ItemKind::Scope => (batched_scope_end(si), Role::ScopeEnd),
                        ItemKind::Call(CallKind::Incomplete) => {
                            unreachable!("incomplete calls are never closed")
                        }
                    };
                    entries.push(entry);
                    terminal_idx[item] = Some(entries.len() as u64);
                    closed[item] = true;
                    roles.push(role);
                }
                Cat::Marker => {
                    entries.push(random_positional_marker(&mut rng));
                    roles.push(Role::Marker);
                    markers_left -= 1;
                }
                Cat::Hint => {
                    entries.push(log_entry());
                    roles.push(Role::Hint);
                    hints_left -= 1;
                }
            }
        }

        let rs = Arc::new(replay_state_over(entries).await);

        // Walk the oplog left-to-right, consuming each entry by its role. Each claimed call's
        // resolution is awaited on its own suspended task.
        let mut tasks: Vec<(usize, tokio::task::JoinHandle<_>)> = Vec::new();
        for (zero_based, role) in roles.iter().enumerate().skip(1) {
            let idx = (zero_based + 1) as u64;
            match *role {
                Role::CallStart(item) => {
                    let handle = rs
                        .claim_concurrent_start(
                            &HostFunctionName::MonotonicClockNow,
                            &DurableFunctionType::ReadLocal,
                        )
                        .await
                        .unwrap_or_else(|e| {
                            panic!("seed {seed}: claim of item {item} at {idx} failed: {e}")
                        });
                    assert_eq!(
                        handle.start_idx(),
                        OplogIndex::from_u64(idx),
                        "seed {seed}: claim of item {item} returned the wrong Start"
                    );
                    let rs2 = rs.clone();
                    tasks.push((
                        item,
                        tokio::spawn(async move { rs2.await_resolution_outcome(handle).await }),
                    ));
                }
                Role::ScopeStart(item) => {
                    let (got, handle) = rs
                        .claim_scope_start(
                            &HostFunctionName::Custom("<scope:batched-write>".to_string()),
                            &DurableFunctionType::WriteRemote,
                            None,
                        )
                        .await
                        .unwrap_or_else(|e| {
                            panic!("seed {seed}: scope claim of item {item} at {idx} failed: {e}")
                        });
                    assert_eq!(
                        got,
                        OplogIndex::from_u64(idx),
                        "seed {seed}: scope claim of item {item} returned the wrong Start"
                    );
                    let rs2 = rs.clone();
                    tasks.push((
                        item,
                        tokio::spawn(async move { rs2.await_resolution_outcome(handle).await }),
                    ));
                }
                Role::Marker => {
                    let (got, _) = rs.get_oplog_entry(None).await.unwrap_or_else(|e| {
                        panic!("seed {seed}: positional read at {idx} ({role:?}) failed: {e}")
                    });
                    assert_eq!(
                        got,
                        OplogIndex::from_u64(idx),
                        "seed {seed}: positional read ({role:?}) returned the wrong index"
                    );
                }
                // Call and scope terminals are auto-drained to their awaiter; hints are skipped
                // by the preceding consume's skip_forward. Neither is walked explicitly.
                Role::CallTerminal(_) | Role::ScopeEnd | Role::Hint => {}
                Role::Placeholder => unreachable!("placeholder is skipped"),
            }
        }

        // Join the suspended awaiter tasks and check each call and scope resolved to its
        // recorded terminal.
        for (item, task) in tasks {
            let outcome = task
                .await
                .expect("awaiter task panicked")
                .unwrap_or_else(|e| panic!("seed {seed}: await of item {item} failed: {e}"));
            let kind = match items[item] {
                ItemKind::Call(kind) => kind,
                ItemKind::Scope => CallKind::Completed,
            };
            match (kind, outcome) {
                (
                    CallKind::Completed,
                    ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. }),
                ) => assert_eq!(
                    end_idx,
                    OplogIndex::from_u64(terminal_idx[item].unwrap()),
                    "seed {seed}: item {item} resolved to the wrong End index"
                ),
                (
                    CallKind::Cancelled,
                    ResolutionOutcome::Resolved(Resolution::Cancelled { cancelled_idx, .. }),
                ) => assert_eq!(
                    cancelled_idx,
                    OplogIndex::from_u64(terminal_idx[item].unwrap()),
                    "seed {seed}: item {item} resolved to the wrong Cancelled index"
                ),
                (CallKind::Incomplete, ResolutionOutcome::Incomplete) => {}
                (kind, other) => panic!(
                    "seed {seed}: item {item} (kind {kind:?}) resolved unexpectedly: {other:?}"
                ),
            }
        }

        assert!(
            rs.at_replay_tail(),
            "seed {seed}: replay did not reach live after the full walk"
        );
        assert!(
            !rs.has_unclaimed_retained_starts(),
            "seed {seed}: the full walk left an unclaimed retained Start"
        );
        let internal = rs.cursor.state.lock().await;
        for (i, &si) in start_idx.iter().enumerate() {
            assert!(
                !internal.starts.is_pending(OplogIndex::from_u64(si)),
                "seed {seed}: item {i} left a registered awaiter"
            );
        }
    }
}

/// An `End` whose `Start` lies inside a deleted region (a jump/revert cut between the pair) is
/// an *orphan terminal*: the cursor must consume it transparently instead of surfacing it to a
/// positional reader, and a later call must still claim and resolve at its true indices.
#[test]
async fn orphan_end_with_deleted_start_is_skipped() {
    // [RecoverySucceeded(1), Start(2), End(2→3), Start(4), End(4→5)] with deleted region [2, 2]: the End at
    // 3 is orphaned; the kept call (4, 5) must claim and resolve normally across it.
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        remove_retry_policy(),
        start_now(),
        end_for(2, 1),
        start_now(),
        end_for(4, 2),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let skipped = DeletedRegions::from_regions([OplogRegion {
        start: OplogIndex::from_u64(2),
        end: OplogIndex::from_u64(2),
    }]);
    let rs = test_replay_state(test_agent_id(), oplog, skipped, None)
        .await
        .expect("failed to build replay state");

    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(
        handle.start_idx(),
        OplogIndex::from_u64(4),
        "the claim must skip the orphan End and land on the kept Start"
    );
    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed { end_idx, .. } => {
            assert_eq!(end_idx, OplogIndex::from_u64(5))
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(rs.at_replay_tail());
}

/// A `Cancelled` orphan (its `Start` deleted) is consumed transparently by a positional drain,
/// bringing replay to live instead of erroring as an unexpected entry.
#[test]
async fn orphan_cancelled_with_deleted_start_is_skipped() {
    // [RecoverySucceeded(1), Start(2), Cancelled(2→3)] with deleted region [2, 2].
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        cancelled_for(2),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let skipped = DeletedRegions::from_regions([OplogRegion {
        start: OplogIndex::from_u64(2),
        end: OplogIndex::from_u64(2),
    }]);
    let rs = test_replay_state(test_agent_id(), oplog, skipped, None)
        .await
        .expect("failed to build replay state");

    let result = rs.try_get_oplog_entry(|_| false).await.unwrap();
    assert!(result.is_none());
    assert!(
        rs.at_replay_tail(),
        "the orphan Cancelled must be drained, reaching live"
    );
}

/// A positional reader (`get_oplog_entry`) skips an orphan terminal and returns the next real
/// entry instead of surfacing the orphan as an unexpected entry.
#[test]
async fn positional_reader_skips_orphan_terminal() {
    // [RecoverySucceeded(1), Start(2), End(2→3), RemoveRetryPolicy(4)] with deleted region [2, 2]: the positional read
    // must consume the orphan End at 3 and return the RemoveRetryPolicy at 4.
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 1),
        remove_retry_policy(),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let skipped = DeletedRegions::from_regions([OplogRegion {
        start: OplogIndex::from_u64(2),
        end: OplogIndex::from_u64(2),
    }]);
    let rs = test_replay_state(test_agent_id(), oplog, skipped, None)
        .await
        .expect("failed to build replay state");

    let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(4));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
    assert!(rs.at_replay_tail());
}

/// The inverse partial deletion — the `Start` kept, its terminal inside a deleted region —
/// reports `Incomplete` (the caller may re-execute the call), never an error or a hang.
#[test]
async fn deleted_terminal_reports_incomplete() {
    // [RecoverySucceeded(1), Start(2), End(2→3)] with deleted region [3, 3].
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 1),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let oplog: Arc<dyn Oplog> = oplog;
    let skipped = DeletedRegions::from_regions([OplogRegion {
        start: OplogIndex::from_u64(3),
        end: OplogIndex::from_u64(3),
    }]);
    let rs = test_replay_state(test_agent_id(), oplog, skipped, None)
        .await
        .expect("failed to build replay state");

    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle.start_idx(), OplogIndex::from_u64(2));
    match rs.await_resolution_outcome(handle).await.unwrap() {
        ResolutionOutcome::Incomplete => {}
        other => panic!("expected Incomplete, got {other:?}"),
    }
    assert!(rs.at_replay_tail());
}

/// How a generated call pair interacts with the deleted regions in
/// [`replay_skips_deleted_regions_fuzz`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deletion {
    /// Both the `Start` and its terminal are kept.
    Kept,
    /// The whole pair lies inside a deleted region (a clean jump/revert cut).
    Pair,
    /// Only the `Start` is deleted: its terminal survives as an *orphan terminal* the cursor
    /// must skip transparently.
    StartOnly,
    /// Only the terminal is deleted: the kept `Start` must report `Incomplete`.
    TerminalOnly,
}

/// Seam 1, deleted regions: a randomized generator that records a run of contiguous
/// call pairs — each terminating in an `End` or a `Cancelled` — and then marks, per pair,
/// either the whole pair, only its `Start`, or only its terminal as belonging to deleted
/// oplog regions. These deliberately include incomplete pairs to exercise cursor selection.
/// Deleted entries must be skipped by the replay cursor entirely — never claimed, never
/// read; orphan terminals (Start deleted, terminal kept) must be consumed transparently;
/// kept `Start`s whose terminal was deleted must report `Incomplete`; and fully kept calls
/// must still claim at their true indices and resolve to their recorded terminal. Deleting
/// a leading region exercises the construction-time jump; deleting a trailing region
/// exercises the jump-to-target transition into live. Seeds are fixed, so any failure
/// reproduces.
#[test]
async fn replay_skips_deleted_regions_fuzz() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    const CASES: u64 = 500;

    for seed in 0..CASES {
        let mut rng = StdRng::seed_from_u64(seed);
        let num_calls = rng.random_range(1..=6usize);

        // Contiguous call pairs after the placeholder: [Start, terminal, Start, terminal, ...],
        // where each terminal is independently an `End` or a `Cancelled`.
        let mut entries = vec![OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        }];
        let mut start_idx = Vec::with_capacity(num_calls);
        let mut terminal_idx = Vec::with_capacity(num_calls);
        let mut is_cancelled = Vec::with_capacity(num_calls);
        let mut deletion = Vec::with_capacity(num_calls);
        let mut nanos = 0u64;
        for _ in 0..num_calls {
            entries.push(start_now());
            let si = entries.len() as u64;
            let cancelled = rng.random_bool(0.3);
            if cancelled {
                entries.push(cancelled_for(si));
            } else {
                nanos += 1;
                entries.push(end_for(si, nanos));
            }
            let ti = entries.len() as u64;
            start_idx.push(si);
            terminal_idx.push(ti);
            is_cancelled.push(cancelled);
            deletion.push(match rng.random_range(0..10u32) {
                0..=3 => Deletion::Kept,
                4..=5 => Deletion::Pair,
                6..=7 => Deletion::StartOnly,
                _ => Deletion::TerminalOnly,
            });
        }

        // Coalesce the deleted entry indices into contiguous regions.
        let mut deleted_indices: std::collections::BTreeSet<u64> =
            std::collections::BTreeSet::new();
        for i in 0..num_calls {
            match deletion[i] {
                Deletion::Kept => {}
                Deletion::Pair => {
                    deleted_indices.insert(start_idx[i]);
                    deleted_indices.insert(terminal_idx[i]);
                }
                Deletion::StartOnly => {
                    deleted_indices.insert(start_idx[i]);
                }
                Deletion::TerminalOnly => {
                    deleted_indices.insert(terminal_idx[i]);
                }
            }
        }
        let mut regions = Vec::new();
        let mut run: Option<(u64, u64)> = None;
        for &idx in &deleted_indices {
            match run {
                Some((s, e)) if idx == e + 1 => run = Some((s, idx)),
                Some((s, e)) => {
                    regions.push((s, e));
                    run = Some((idx, idx));
                }
                None => run = Some((idx, idx)),
            }
        }
        if let Some((s, e)) = run {
            regions.push((s, e));
        }

        let oplog = Arc::new(InMemoryOplog::new());
        for entry in entries {
            oplog.add(entry).await.unwrap();
        }
        let oplog: Arc<dyn Oplog> = oplog;
        let skipped = DeletedRegions::from_regions(regions.iter().map(|&(s, e)| OplogRegion {
            start: OplogIndex::from_u64(s),
            end: OplogIndex::from_u64(e),
        }));
        let rs = test_replay_state(test_agent_id(), oplog, skipped, None)
            .await
            .expect("failed to build replay state");

        // Claim only the calls whose `Start` is kept, in order; the cursor must jump over
        // every deleted region and transparently consume every orphan terminal.
        let mut handles = Vec::new();
        for i in 0..num_calls {
            if matches!(deletion[i], Deletion::Pair | Deletion::StartOnly) {
                continue;
            }
            let handle = rs
                .claim_concurrent_start(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .await
                .unwrap_or_else(|e| panic!("seed {seed}: claim of kept call {i} failed: {e}"));
            assert_eq!(
                handle.start_idx(),
                OplogIndex::from_u64(start_idx[i]),
                "seed {seed}: kept call {i} claimed a wrong (possibly deleted) Start"
            );
            handles.push((i, handle));
        }

        for (i, handle) in handles {
            match deletion[i] {
                Deletion::Kept => {
                    match rs.await_resolution(handle).await.unwrap_or_else(|e| {
                        panic!("seed {seed}: await of kept call {i} failed: {e}")
                    }) {
                        Resolution::Completed { end_idx: ti, .. } if !is_cancelled[i] => {
                            assert_eq!(
                                ti,
                                OplogIndex::from_u64(terminal_idx[i]),
                                "seed {seed}: kept call {i} resolved to the wrong End"
                            )
                        }
                        Resolution::Cancelled {
                            cancelled_idx: ti, ..
                        } if is_cancelled[i] => {
                            assert_eq!(
                                ti,
                                OplogIndex::from_u64(terminal_idx[i]),
                                "seed {seed}: kept call {i} resolved to the wrong Cancelled"
                            )
                        }
                        other => panic!(
                            "seed {seed}: kept call {i} (cancelled: {}) resolved to the wrong terminal kind: {other:?}",
                            is_cancelled[i]
                        ),
                    }
                }
                Deletion::TerminalOnly => {
                    match rs
                        .await_resolution_outcome(handle)
                        .await
                        .unwrap_or_else(|e| {
                            panic!("seed {seed}: await of terminal-deleted call {i} failed: {e}")
                        }) {
                        ResolutionOutcome::Incomplete => {}
                        other => panic!(
                            "seed {seed}: terminal-deleted call {i} expected Incomplete, got {other:?}"
                        ),
                    }
                }
                Deletion::Pair | Deletion::StartOnly => unreachable!(),
            }
        }

        // Any trailing orphan terminals (a Start-deleted call at the end of the layout) are
        // only consumed when something drives the cursor: drain and expect no real entry.
        let trailing = rs
            .try_get_oplog_entry(|_| false)
            .await
            .unwrap_or_else(|e| panic!("seed {seed}: final drain failed: {e}"));
        assert!(
            trailing.is_none(),
            "seed {seed}: final drain unexpectedly returned an entry: {trailing:?}"
        );

        assert!(
            rs.at_replay_tail(),
            "seed {seed}: replay did not reach live after skipping deleted regions"
        );
    }
}

fn suspend() -> OplogEntry {
    OplogEntry::Suspend {
        timestamp: Timestamp::now_utc(),
    }
}

/// A batched-write scope `Start` exactly as `begin_function` records it: request-less,
/// top-level, `WriteRemote`.
fn batched_scope_start() -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: HostFunctionName::Custom("<scope:batched-write>".to_string()),
        invocation_id: None,
        observational_owner: None,
        request: None,
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    }
}

/// A batched-write scope `Start` recorded by an entity body at `parent`.
fn nested_batched_scope_start(parent: u64) -> OplogEntry {
    let mut entry = batched_scope_start();
    let OplogEntry::Start {
        parent_start_index,
        function_name,
        ..
    } = &mut entry
    else {
        unreachable!();
    };
    *parent_start_index = Some(OplogIndex::from_u64(parent));
    *function_name = HostFunctionName::Custom("<scope:batched-write>".to_string());
    entry
}

/// A batched-write scope `End` exactly as `end_function` records it: response-less,
/// `forced_commit: true`.
fn batched_scope_end(start_index: u64) -> OplogEntry {
    OplogEntry::End {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(start_index),
        response: None,
        forced_commit: true,
        span_finished: None,
        span_attributes: None,
        tool_contract: None,
    }
}

/// A host-call `Start` nested in the batched-write scope at `parent`, exactly as the
/// sequential adapter records followup batched invocations:
/// `parent_start_index: Some(scope)`, `WriteRemote`.
fn batched_child_start(parent: u64) -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: Some(OplogIndex::from_u64(parent)),
        function_name: HostFunctionName::MonotonicClockNow,
        invocation_id: None,
        observational_owner: None,
        request: Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
            HostRequestNoInput {},
        )))),
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    }
}

/// A representative oplog written by the sequential adapter, where every host call is an
/// *adjacent* `Start`/`End` pair appended atomically via `Oplog::add_pair`, must replay cleanly
/// through the concurrent resolver.
///
/// The fixture is synthesized in the exact shapes the sequential writers produced
/// (`OplogOps::add_completed_host_call`, `begin_function` / `end_function`), covering:
/// - plain adjacent host-call pairs,
/// - a hint entry (`Suspend`) between calls,
/// - an adjacent pair between positional retry-policy removals,
/// - a batched-write scope (request-less scope `Start`, a child call pair recorded with
///   `parent_start_index: Some(scope)` / `WriteRemote`, and the
///   response-less, forced-commit scope `End`),
/// - no `Cancelled` entries and no overlapping calls anywhere.
///
/// Replay drives the same claim/await sequence the sequential durability layer performs:
/// each call is claimed then awaited immediately, scope `End`s resolve through the
/// resolver, and positional markers are consumed by `get_oplog_entry`.
#[test]
async fn pre_migration_adjacent_pair_oplog_replays_through_concurrent_resolver() {
    // [ 1: RemoveRetryPolicy,
    //   2: Start(A), 3: End(A=2, 41),
    //   4: Suspend (hint),
    //   5: Start(B), 6: End(B=5, 42),
    //   7: RemoveRetryPolicy, 8: Start(C), 9: End(C=8, 43), 10: RemoveRetryPolicy(7),
    //   11: Start(scope), 12: Start(D, parent=11), 13: End(D=12, 44), 14: End(scope=11) ]
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 41),
        suspend(),
        start_now(),
        end_for(5, 42),
        remove_retry_policy(),
        start_now(),
        end_for(8, 43),
        remove_other_retry_policy(),
        batched_scope_start(),
        batched_child_start(11),
        end_for(12, 44),
        batched_scope_end(11),
    ])
    .await;

    // Call A: claim + immediate await, the sequential replay pattern. The recorded
    // response payload must round-trip through the resolution.
    let handle_a = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_a.start_idx(), OplogIndex::from_u64(2));
    match rs.await_resolution(handle_a).await.unwrap() {
        Resolution::Completed {
            end_idx, response, ..
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(3));
            match response {
                Some(payload) => assert_eq!(
                    inline_response(payload),
                    HostResponse::MonotonicClockTimestamp(HostResponseMonotonicClockTimestamp {
                        nanos: 41
                    })
                ),
                other => panic!("expected inline response payload, got {other:?}"),
            }
        }
        other => panic!("expected Completed for A, got {other:?}"),
    }

    // Call B: the Suspend hint between the pairs is skipped transparently by the claim.
    let handle_b = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_b.start_idx(), OplogIndex::from_u64(5));
    match rs.await_resolution(handle_b).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(6)),
        other => panic!("expected Completed for B, got {other:?}"),
    }

    // Retry-policy removals are positional; call C replays between them.
    let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(7));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));

    let handle_c = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle_c.start_idx(), OplogIndex::from_u64(8));
    match rs.await_resolution(handle_c).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(9)),
        other => panic!("expected Completed for C, got {other:?}"),
    }

    let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(10));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));

    // Batched-write scope: scope Start claims through the resolver, the child call
    // is claimed by identity (parent_start_index), and the scope End resolves response-less.
    let scope_name = HostFunctionName::Custom("<scope:batched-write>".to_string());
    let (scope_idx, scope_handle) = rs
        .claim_scope_start(&scope_name, &DurableFunctionType::WriteRemote, None)
        .await
        .unwrap();
    assert_eq!(scope_idx, OplogIndex::from_u64(11));

    let handle_d = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::WriteRemote,
            OplogIndex::from_u64(11),
        )
        .await
        .unwrap();
    assert_eq!(handle_d.start_idx(), OplogIndex::from_u64(12));
    match rs.await_resolution(handle_d).await.unwrap() {
        Resolution::Completed { end_idx, .. } => assert_eq!(end_idx, OplogIndex::from_u64(13)),
        other => panic!("expected Completed for D, got {other:?}"),
    }

    match rs.await_resolution_outcome(scope_handle).await.unwrap() {
        ResolutionOutcome::Resolved(Resolution::Completed {
            end_idx, response, ..
        }) => {
            assert_eq!(end_idx, OplogIndex::from_u64(14));
            assert!(response.is_none(), "scope End must be response-less");
        }
        other => panic!("expected Completed for the scope, got {other:?}"),
    }

    // The whole sequential oplog is consumed: replay is over and nothing is left pending.
    assert!(rs.at_replay_tail(), "replay must reach live at the end");
    let internal = rs.cursor.state.lock().await;
    assert!(
        !internal.starts.is_pending(OplogIndex::from_u64(2))
            && !internal.starts.is_pending(OplogIndex::from_u64(5))
            && !internal.starts.is_pending(OplogIndex::from_u64(8))
            && !internal.starts.is_pending(OplogIndex::from_u64(11))
            && !internal.starts.is_pending(OplogIndex::from_u64(12)),
        "no resolver awaiter may remain pending after a full replay"
    );
}

async fn wallet_replay_fixture(
    entries: Vec<OplogEntry>,
    target: u64,
    boundary: Arc<tokio::sync::Mutex<()>>,
) -> (
    ReplayState,
    Arc<crate::worker::owner_wallet::OwnerWallet>,
    Arc<InMemoryOplog>,
    Arc<crate::services::card_interest::CardInterestIndex>,
) {
    use crate::worker::owner_wallet::{OwnerWallet, WalletBaseline};
    use crate::worker::tasks::{RuntimeAppendTasks, WorkerTasks};
    use golem_common::model::agent::ResolvedOwnerContext;

    let metadata = wallet_test_component(ComponentId::new(), EnvironmentId::new());
    let owner_id = OwnedAgentId::new(metadata.environment_id, &AgentId::random_reserved());
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in entries {
        oplog.add(entry).await.unwrap();
    }
    let baseline = WalletBaseline::new(
        owner_id.clone(),
        ResolvedOwnerContext::OplogProcessor,
        Arc::new(WalletComponentService {
            metadata: metadata.clone(),
            revisions: Default::default(),
        }),
        &metadata,
        &golem_common::model::AgentStatusRecord::default(),
        None,
        Vec::new(),
    )
    .unwrap();
    let interest_index = Arc::new(crate::services::card_interest::CardInterestIndex::new());
    let wallet = OwnerWallet::new(
        baseline,
        Arc::new(RuntimeAppendTasks::default()),
        WorkerTasks::default(),
        boundary,
        interest_index.clone(),
    )
    .await
    .unwrap();
    wallet.activate_interest().await;
    let replay = ReplayState::new_for_owner(
        None,
        owner_id,
        oplog.clone(),
        DeletedRegions::default(),
        None,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        OplogIndex::from_u64(target),
        Some(wallet.clone()),
        false,
        ReplayOverlap::SERIAL,
    )
    .await
    .unwrap();
    (replay, wallet, oplog, interest_index)
}

#[test]
async fn standalone_wallet_registry_interest_excludes_only_its_exact_local_initial_card() {
    use crate::worker::owner_wallet::{OwnerWallet, WalletBaseline};
    use crate::worker::tasks::{RuntimeAppendTasks, WorkerTasks};
    use golem_common::model::agent::ResolvedOwnerContext;

    // An MCP import without an issued card holds only its local transport card. An issued
    // card, whether an MCP import's or a declaration's, is a registry card and takes part in
    // revocation.
    for (mcp_import, issued_card) in [(true, false), (true, true), (false, true)] {
        let mut owner_context = crate::test_tools::standalone_owner();
        let ResolvedOwnerContext::StandaloneTool(invocation) = &mut owner_context else {
            unreachable!()
        };
        let mut issued = invocation
            .activation
            .registered_tool
            .configuration
            .initial_permissions
            .to_polymorphic_card();
        issued.system_card = false;
        issued.parent_ids = vec![CardId::new()];
        if mcp_import {
            invocation.activation.mcp_import =
                Some(Box::new(golem_common::model::entity::McpImportActivation {
                    source: golem_common::model::mcp_import::McpImportSource {
                        environment_id: invocation.consumer.environment_id,
                        deployment_revision: invocation
                            .activation
                            .registered_tool
                            .deployment_revision,
                        import_index: 0,
                        upstream_tool_name: "lookup".into(),
                    },
                    protocol_version: "2026-07-28".into(),
                    projected_tool: Vec::new(),
                    issued_initial_card: issued_card.then(|| issued.clone()),
                }));
        } else {
            invocation.activation.registered_tool.initial_card = Some(issued.clone());
        }
        let ResolvedOwnerContext::StandaloneTool(invocation) = &owner_context else {
            unreachable!()
        };
        let initial = crate::durable_host::standalone_initial_card(invocation)
            .unwrap()
            .unwrap();
        if issued_card {
            assert_eq!(initial.card_id(), issued.card_id);
            assert_eq!(initial.parent_ids(), issued.parent_ids);
        }
        let metadata =
            wallet_test_component(ComponentId::new(), invocation.consumer.environment_id);
        let owner_id = OwnedAgentId::new(metadata.environment_id, &AgentId::random_reserved());
        let baseline = WalletBaseline::new(
            owner_id,
            owner_context,
            Arc::new(WalletComponentService {
                metadata,
                revisions: Default::default(),
            }),
            None,
            &golem_common::model::AgentStatusRecord::default(),
            None,
            Vec::new(),
        )
        .unwrap();
        let index = Arc::new(crate::services::card_interest::CardInterestIndex::new());
        let wallet = OwnerWallet::new(
            baseline,
            Arc::new(RuntimeAppendTasks::default()),
            WorkerTasks::default(),
            Arc::new(tokio::sync::Mutex::new(())),
            index.clone(),
        )
        .await
        .unwrap();
        wallet.activate_interest().await;
        assert!(wallet.validate_current().is_ok());
        assert!(wallet.snapshot().cards.contains_key(&initial.card_id()));
        assert_eq!(index.tracked_card_ids().await.is_empty(), !issued_card);
        assert_eq!(wallet.is_local_initial_card(&initial), !issued_card);

        let mut unrelated = stored_test_card(CardId::new());
        let StoredCard::Concrete(card) = &mut unrelated else {
            unreachable!()
        };
        card.system_card = true;
        let before = wallet.snapshot();
        let mut installed = before.as_ref().clone();
        installed
            .cards
            .insert(unrelated.card_id(), Arc::new(unrelated.clone()));
        wallet.publish(&before, Arc::new(installed)).unwrap();
        assert_eq!(
            index.tracked_card_ids().await.len(),
            if issued_card { 2 } else { 1 }
        );

        // Scope roots remain registry-backed even when their ID names the local card.
        let scope = wallet.interest.contribute(None, &[initial.card_id()]);
        assert_eq!(index.tracked_card_ids().await.len(), 2);
        drop(scope);

        let mut conflicting = initial.clone();
        let StoredCard::Concrete(card) = &mut conflicting else {
            unreachable!()
        };
        card.expires_at = Some(jiff::Timestamp::UNIX_EPOCH);
        let before = wallet.snapshot();
        let mut replaced = before.as_ref().clone();
        replaced
            .cards
            .insert(conflicting.card_id(), Arc::new(conflicting));
        wallet.publish(&before, Arc::new(replaced)).unwrap();
        assert_eq!(index.tracked_card_ids().await.len(), 2);

        let before = wallet.snapshot();
        let mut removed = before.as_ref().clone();
        removed.cards.remove(&initial.card_id());
        wallet.publish(&before, Arc::new(removed)).unwrap();
        assert!(!wallet.snapshot().cards.contains_key(&initial.card_id()));
        assert_eq!(index.tracked_card_ids().await, [unrelated.card_id()]);
    }
}

#[test]
#[test_r::timeout("60s")]
async fn wallet_replay_batches_share_membership_and_release_retained_prefixes() {
    for count in [512, 2048] {
        for delayed_entity in [false, true] {
            let parent = OplogIndex::from_u64(2);
            let start = OplogIndex::from_u64(4);
            let mut entries = vec![remove_retry_policy(), start_now(), remove_retry_policy()];
            if delayed_entity {
                entries.push(rejected_tool_reconstruction_start(parent));
            }
            let mut audits = Vec::with_capacity(count);
            for generation in 1..=count {
                entries.push(OplogEntry::card_installed(
                    delayed_entity.then_some(start),
                    None,
                    Box::new(stored_test_card(CardId::new())),
                    generation as u64,
                ));
                let audit = stored_test_card(CardId::new());
                audits.push(audit.clone());
                entries.push(OplogEntry::CardDerived {
                    timestamp: Timestamp::now_utc(),
                    entity_parent_start_index: delayed_entity.then_some(start),
                    card: Box::new(audit),
                    wallet_generation: generation as u64,
                    transfer_id: None,
                });
            }
            if delayed_entity {
                entries.push(end_for(4, 1));
            }
            entries.push(end_for(2, 0));
            entries.push(remove_retry_policy());
            let target = entries.len() as u64;
            let (rs, wallet, oplog, _interest) =
                wallet_replay_fixture(entries, target, Arc::new(tokio::sync::Mutex::new(()))).await;
            let owner = rs
                .claim_concurrent_start(
                    &HostFunctionName::MonotonicClockNow,
                    &DurableFunctionType::ReadLocal,
                )
                .await
                .unwrap();
            assert_eq!(owner.start_idx(), parent);
            assert_eq!(
                rs.get_oplog_entry(None).await.unwrap().0,
                OplogIndex::from_u64(3)
            );
            if delayed_entity {
                let mut tx = rs.cursor.tx().await.unwrap();
                tx.try_get_oplog_entry(|_| false).await.unwrap();
                rs.cursor.finish_tx(tx);
            }

            // Observe the actual pending/deferred batch without releasing its receipts. All
            // projection tasks may finish while a Store has yet to receive any of these events.
            let events = if delayed_entity {
                rs.cursor
                    .state
                    .lock()
                    .await
                    .starts
                    .get_retained(&start)
                    .unwrap()
                    .deferred_events
                    .iter()
                    .map(|(_, event)| event.clone())
                    .collect::<Vec<_>>()
            } else {
                rs.cursor.pending_replay_events.lock().unwrap().clone()
            };
            let reads = oplog.reads.lock().unwrap().clone();
            let mut projections = Vec::new();
            for event in &events {
                if let ReplayEvent::Projected { receipt, .. } = event {
                    projections.push(receipt.result.clone().await.unwrap());
                }
            }
            assert_eq!(projections.len(), count * 2);
            let mut payloads = HashSet::new();
            let mut entries = HashSet::new();
            for (i, pair) in projections.as_chunks::<2>().0.iter().enumerate() {
                assert_eq!(pair[0].wallet.cards.len(), i + 2);
                assert_eq!(pair[0].wallet.generation, (i + 1) as u64);
                assert!(
                    pair[0].wallet.cards.ptr_eq(&pair[1].wallet.cards),
                    "an unchanged-membership audit copied its predecessor"
                );
                for projection in pair {
                    for card in projection.wallet.cards.values() {
                        payloads.insert(Arc::as_ptr(card) as usize);
                        entries.insert(std::ptr::from_ref(card) as usize);
                    }
                }
            }
            assert_eq!(
                payloads.len(),
                count + 1,
                "unchanged card payloads were copied"
            );
            assert!(
                entries.len() < count * 128,
                "retained membership entries {} approach independently copied prefixes for {count} installs",
                entries.len()
            );
            eprintln!(
                "wallet batch: installs={count}, delayed={delayed_entity}, payloads={}, membership entries={}",
                payloads.len(),
                entries.len()
            );
            assert_eq!(*oplog.reads.lock().unwrap(), reads);

            let weak = projections.iter().map(Arc::downgrade).collect::<Vec<_>>();
            drop(projections);
            drop(events);
            // Audits retain their prefix independently of Store delivery. A body's audits retire
            // with the body; a parent-less audit retires at the first close after its
            // consumption. Only the latest projection should survive settlement.
            if delayed_entity {
                let mut handle = claim_rejected_tool_reconstruction(&rs, parent).await;
                let mut reconstruction = handle.take_historical_reconstruction().unwrap();
                let entity = wallet.entity_replay_wallet(start).unwrap();
                assert_eq!(entity.receipt().result.await.unwrap().wallet.generation, 0);
                rs.await_resolution(handle).await.unwrap();
                reconstruction.body_settled();
                drop(reconstruction);
                drop(entity);
                assert!(wallet.entity_replay_wallet(start).is_err());
            } else {
                wallet.finish_replayed_invocation();
                assert!(
                    weak.iter()
                        .skip(1)
                        .step_by(2)
                        .all(|weak| weak.upgrade().is_some()),
                    "a close released the prefix of an unconsumed audit"
                );
                for audit in &audits {
                    assert!(
                        wallet
                            .recorded_derivation(parent, None, audit)
                            .await
                            .unwrap()
                    );
                }
                wallet.finish_replayed_invocation();
                assert!(
                    audits
                        .iter()
                        .all(|audit| !wallet.has_recorded_derivation(audit.card_id()))
                );
            }
            drop(rs.take_new_replay_events());
            assert!(
                weak[..weak.len() - 1]
                    .iter()
                    .all(|weak| weak.upgrade().is_none())
            );
            assert!(weak.last().unwrap().upgrade().is_some());
            assert_eq!(*oplog.reads.lock().unwrap(), reads);
        }
    }
}

#[test]
#[test_r::timeout("10s")]
async fn entity_wallet_prefix_is_bound_to_consumption_not_store_construction() {
    for (claim_early, body_before_start) in [(true, false), (false, false), (true, true)] {
        let parent = OplogIndex::from_u64(2);
        let start = OplogIndex::from_u64(5);
        let first = stored_test_card(CardId::new());
        let second = stored_test_card(CardId::new());
        let (rs, wallet, _oplog, _interest) = wallet_replay_fixture(
            vec![
                remove_retry_policy(),
                start_now(),
                if body_before_start {
                    anchored_remove_retry_policy(5)
                } else {
                    remove_retry_policy()
                },
                OplogEntry::card_installed(None, None, Box::new(first), 1),
                rejected_tool_reconstruction_start(parent),
                OplogEntry::card_installed(None, None, Box::new(second), 2),
                end_for(5, 1),
                end_for(2, 0),
                remove_retry_policy(),
            ],
            9,
            Arc::new(tokio::sync::Mutex::new(())),
        )
        .await;
        let owner = rs
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        assert_eq!(owner.start_idx(), parent);
        let mut handle = if claim_early {
            Some(claim_rejected_tool_reconstruction(&rs, parent).await)
        } else {
            None
        };
        if claim_early {
            // A pre-Start body can observe its claim prefix before its positional policy call.
            assert_eq!(
                wallet
                    .entity_replay_wallet(start)
                    .unwrap()
                    .receipt()
                    .result
                    .await
                    .unwrap()
                    .wallet
                    .generation,
                0
            );
        }
        let (index, _) = rs
            .get_oplog_entry(body_before_start.then_some(start))
            .await
            .unwrap();
        assert_eq!(index, OplogIndex::from_u64(3));
        // Ordinary draining passes the entity Start and its later wallet mutation. A late claim
        // and delayed Store construction must still use the earlier entity prefix.
        let mut tx = rs.cursor.tx().await.unwrap();
        tx.try_get_oplog_entry(|_| false).await.unwrap();
        rs.cursor.finish_tx(tx);
        if handle.is_none() {
            handle = Some(claim_rejected_tool_reconstruction(&rs, parent).await);
        }
        let mut handle = handle.unwrap();
        let mut reconstruction = handle.take_historical_reconstruction().unwrap();
        let entity = wallet.entity_replay_wallet(start).unwrap();
        assert_eq!(
            entity.receipt().result.await.unwrap().wallet.generation,
            if body_before_start { 0 } else { 1 }
        );
        assert_eq!(
            wallet
                .latest_replay_receipt()
                .result
                .await
                .unwrap()
                .wallet
                .generation,
            2
        );
        rs.await_resolution(handle).await.unwrap();
        reconstruction.body_settled();
        drop(reconstruction);
        assert!(wallet.entity_replay_wallet(start).is_err());
        // A retained Store can keep its frozen evidence after the reconstruction guard releases.
        assert_eq!(
            entity.receipt().result.await.unwrap().wallet.generation,
            if body_before_start { 0 } else { 1 }
        );
    }
}

#[test]
#[test_r::timeout("10s")]
async fn benign_card_suffix_reconstructs_before_wallet_boundary() {
    let card = stored_test_card(CardId::new());
    let (rs, wallet, oplog, _interest_index) = wallet_replay_fixture(
        vec![
            remove_retry_policy(),
            OplogEntry::card_installed(None, None, Box::new(card.clone()), 1),
            remove_retry_policy(),
        ],
        3,
        Arc::new(tokio::sync::Mutex::new(())),
    )
    .await;
    let canonical = wallet.snapshot();
    rs.get_oplog_entry(None).await.unwrap();
    assert!(!rs.is_live_published());
    assert!(matches!(
        rs.publish_primary_live(&replay_linear_memory())
            .await
            .unwrap(),
        ReplayToLiveOutcome::Live { .. }
    ));
    let reads = oplog.reads.lock().unwrap().clone();
    let receipt = wallet.latest_replay_receipt().result.await.unwrap();
    assert_eq!(receipt.wallet.cards[&card.card_id()].as_ref(), &card);
    assert!(Arc::ptr_eq(&canonical, &wallet.snapshot()));
    drop(wallet.lock_boundary().await.unwrap());
    assert_eq!(wallet.snapshot().cards[&card.card_id()].as_ref(), &card);
    assert_eq!(wallet.snapshot().generation, 1);
    assert_eq!(*oplog.reads.lock().unwrap(), reads);
}

#[test]
#[test_r::timeout("10s")]
async fn wallet_boundary_rechecks_grown_target_and_refuses_growth_after_live_commit() {
    use crate::worker::owner_wallet::WalletCommit;

    let historical = stored_test_card(CardId::new());
    let live = stored_test_card(CardId::new());
    let boundary = Arc::new(tokio::sync::Mutex::new(()));
    let contention = boundary.clone().lock_owned().await;
    let (rs, wallet, oplog, _interest_index) = wallet_replay_fixture(
        vec![
            remove_retry_policy(),
            start_now(),
            OplogEntry::card_installed(None, None, Box::new(historical.clone()), 1),
        ],
        2,
        boundary,
    )
    .await;
    let canonical = wallet.snapshot();
    let acquisition = wallet.lock_boundary();
    tokio::pin!(acquisition);
    assert!(futures::poll!(acquisition.as_mut()).is_pending());
    rs.try_get_oplog_entry(|_| true).await.unwrap().unwrap();
    assert!(rs.at_replay_tail());
    assert!(futures::poll!(acquisition.as_mut()).is_pending());
    rs.set_replay_target(OplogIndex::from_u64(3)).await.unwrap();
    drop(contention);
    assert!(futures::poll!(acquisition.as_mut()).is_pending());
    assert!(Arc::ptr_eq(&canonical, &wallet.snapshot()));
    assert!(
        rs.get_oplog_entry_agent_invocation_started()
            .await
            .unwrap()
            .is_none()
    );
    let acquired = acquisition.await.unwrap();
    assert_eq!(
        wallet.snapshot().cards[&historical.card_id()].as_ref(),
        &historical
    );
    let reads = oplog.reads.lock().unwrap().clone();
    let commit = WalletCommit::prepare(
        acquired,
        OplogEntry::card_installed(None, None, Box::new(live.clone()), 0),
    )
    .await
    .unwrap();
    commit.validate_before_append().unwrap();
    let index = oplog.add(commit.entry()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    commit.publish().unwrap();
    drop(commit);
    let published = wallet.snapshot();
    assert_eq!(published.cards[&live.card_id()].as_ref(), &live);
    assert_eq!(published.cards[&historical.card_id()].as_ref(), &historical);
    assert_eq!(published.generation, 2);
    assert_eq!(*oplog.reads.lock().unwrap(), reads);
    assert!(rs.set_replay_target(index).await.is_err());
    assert!(wallet.validate_current().is_err());
    assert!(wallet.lock_boundary().await.is_err());
    assert!(Arc::ptr_eq(&published, &wallet.snapshot()));
    assert_eq!(*oplog.reads.lock().unwrap(), reads);
}

#[test]
#[test_r::timeout("10s")]
async fn card_audit_wait_drains_unclaimed_same_store_accessor_without_rescan() {
    let card = stored_test_card(CardId::new());
    let (rs, wallet, oplog, _interest_index) = wallet_replay_fixture(
        vec![
            remove_retry_policy(),
            start_now(),
            end_for(2, 42),
            start_now(),
            end_for(4, 43),
            OplogEntry::CardDerived {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                card: Box::new(card.clone()),
                wallet_generation: 0,
                transfer_id: None,
            },
            remove_retry_policy(),
        ],
        7,
        Arc::new(tokio::sync::Mutex::new(())),
    )
    .await;
    let first = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert!(!wallet.has_recorded_derivation(card.card_id()));
    assert!(!rs.has_unclaimed_retained_starts());
    rs.await_card_derivation(card.card_id(), OplogIndex::from_u64(4), None)
        .await
        .unwrap();
    assert!(rs.has_unclaimed_retained_starts());
    assert!(wallet.has_recorded_derivation(card.card_id()));
    assert!(matches!(
        rs.await_resolution(first).await.unwrap(),
        Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(3)
    ));
    let reads = oplog.reads.lock().unwrap().clone();
    rs.await_card_derivation(card.card_id(), OplogIndex::from_u64(4), None)
        .await
        .unwrap();
    assert!(
        wallet
            .recorded_derivation(OplogIndex::from_u64(4), None, &card)
            .await
            .unwrap()
    );
    wallet.latest_replay_receipt().result.await.unwrap();
    assert_eq!(*oplog.reads.lock().unwrap(), reads);
    let retained = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(retained.start_idx(), OplogIndex::from_u64(4));
    assert!(matches!(
        rs.await_resolution(retained).await.unwrap(),
        Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(5)
    ));
    assert!(!rs.has_unclaimed_retained_starts());
}

/// A retained task commits the audit of a runtime card after the persist `End`, so another
/// invocation can start and finish between them. The audit wait leaves those records to the
/// replay driver and waits for the audit, instead of reporting a missing audit.
#[test]
#[test_r::timeout("10s")]
async fn card_audit_wait_leaves_another_invocations_records_between_end_and_audit() {
    let card = stored_test_card(CardId::new());
    let (rs, wallet, _oplog, _interest_index) = wallet_replay_fixture(
        vec![
            remove_retry_policy(),
            start_now(),
            end_for(2, 42),
            unpinned_invocation_started(),
            invocation_finished(),
            OplogEntry::CardDerived {
                timestamp: Timestamp::now_utc(),
                entity_parent_start_index: None,
                card: Box::new(card.clone()),
                wallet_generation: 0,
                transfer_id: None,
            },
            remove_retry_policy(),
        ],
        7,
        Arc::new(tokio::sync::Mutex::new(())),
    )
    .await;
    let persist = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert!(matches!(
        rs.await_resolution(persist).await.unwrap(),
        Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(3)
    ));
    let audit = rs.await_card_derivation(card.card_id(), OplogIndex::from_u64(2), None);
    tokio::pin!(audit);
    tokio::select! {
        result = &mut audit => panic!(
            "the audit wait ended while the other invocation's records were at the head: {result:?}"
        ),
        () = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
    }
    assert!(!wallet.has_recorded_derivation(card.card_id()));
    enter_invocation(&rs).await;
    assert!(read_invocation_finished(&rs).await.unwrap().is_some());
    audit.await.unwrap();
    assert!(wallet.has_recorded_derivation(card.card_id()));
}

#[test]
async fn custom_claim_rejects_invocation_id_collision() {
    let scope_name = HostFunctionName::Custom("invocation-id-collision".to_string());
    let conflicting_start = OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: scope_name.clone(),
        invocation_id: Some(test_invocation_id(7)),
        observational_owner: None,
        request: None,
        durable_function_type: DurableFunctionType::ReadLocal,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    };
    let rs = replay_state_over(vec![
        remove_retry_policy(),
        unpinned_invocation_started(),
        conflicting_start,
    ])
    .await;
    enter_invocation(&rs).await;

    let result = rs
        .claim_custom_start_for_store(
            &scope_name,
            &DurableFunctionType::WriteRemote,
            None,
            test_invocation_id(7),
            false,
        )
        .await;
    let error = match result {
        Ok(_) => panic!("a Start with the same invocation id must not be treated as absent"),
        Err(error) => error,
    };

    // Only the identity differs: the recorded scope has the same name and invocation id.
    assert_start_divergence(
        &error,
        3,
        scope_name.clone(),
        scope_name,
        &[
            StartIdentityField::FunctionType,
            StartIdentityField::RequestPresence,
        ],
    );
    assert!(!rs.at_replay_tail());
}

#[test]
async fn entity_owned_scope_claim_requires_the_recorded_parent() {
    let parent = OplogIndex::from_u64(2);
    let scope_start = OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: Some(parent),
        function_name: HostFunctionName::Custom("<scope:batched-write>".to_string()),
        invocation_id: None,
        observational_owner: None,
        request: None,
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    };
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        scope_start,
        batched_scope_end(3),
    ])
    .await;
    let owner = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(owner.start_idx(), parent);
    let scope_name = HostFunctionName::Custom("<scope:batched-write>".to_string());

    rs.claim_scope_start(
        &scope_name,
        &DurableFunctionType::WriteRemote,
        Some(OplogIndex::from_u64(8)),
    )
    .await
    .expect_err("a scope claim must not steal a sibling entity invocation's scope");

    let (scope_index, handle) = rs
        .claim_scope_start(&scope_name, &DurableFunctionType::WriteRemote, Some(parent))
        .await
        .unwrap();
    assert_eq!(scope_index, OplogIndex::from_u64(3));
    assert!(matches!(
        rs.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));
}

#[test]
fn start_claim_requires_the_recorded_observational_owner() {
    let owner = OplogIndex::from_u64(7);
    let scope_name = HostFunctionName::Custom("<scope:batched-write>".to_string());
    let scope_start = OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: scope_name.clone(),
        invocation_id: None,
        observational_owner: Some(owner),
        request: None,
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    };

    assert!(
        StartClaim::scope(&scope_name, &DurableFunctionType::WriteRemote, None,)
            .with_observational_owner(Some(owner))
            .matches_start_identity(&scope_start)
    );
    assert!(
        !StartClaim::scope(&scope_name, &DurableFunctionType::WriteRemote, None,)
            .matches_start_identity(&scope_start),
        "an unowned replay claim must not steal an observationally owned scope"
    );

    let call_start = OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: HostFunctionName::MonotonicClockNow,
        invocation_id: None,
        observational_owner: Some(owner),
        request: Some(OplogPayload::Inline(Box::new(HostRequest::NoInput(
            HostRequestNoInput {},
        )))),
        durable_function_type: DurableFunctionType::ReadLocal,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    };
    assert!(
        StartClaim::unowned(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .with_observational_owner(Some(owner))
        .matches_start_identity(&call_start)
    );
}

/// Pins the exact "expected" label a [`StartClaim`] renders for `unexpected_oplog_entry` claim
/// errors, so diagnostic wording does not silently drift.
#[test]
fn start_claim_expected_descriptions_are_stable() {
    use super::claims::StartClaim;

    let name = HostFunctionName::MonotonicClockNow;

    assert_eq!(
        StartClaim::scope(&name, &DurableFunctionType::WriteRemote, None).expected_description(),
        format!("Start {{ {name}, WriteRemote, request: None, parent_start_index: None }}")
    );

    assert_eq!(
        StartClaim::unowned(&name, &DurableFunctionType::ReadRemote).expected_description(),
        format!("Start {{ {name}, ReadRemote, request: Some(..), parent_start_index: None }}")
    );
    assert_eq!(
        StartClaim::owned(
            &name,
            &DurableFunctionType::WriteRemote,
            OplogIndex::from_u64(4),
        )
        .expected_description(),
        format!(
            "Start {{ {name}, WriteRemote, request: Some(..), parent_start_index: Some(OplogIndex(4)) }}"
        )
    );
    assert_eq!(
        StartClaim::owned(
            &name,
            &DurableFunctionType::ReadRemote,
            OplogIndex::from_u64(7)
        )
        .with_invocation_id(Some(test_invocation_id(3)))
        .expected_description(),
        format!(
            "Start {{ {name}, ReadRemote, request: Some(..), parent_start_index: Some(OplogIndex(7)) }} with invocation id 2#3"
        )
    );
    assert_eq!(
        StartClaim::tool_invocation(
            &HostFunctionName::GolemEntityInvoke,
            &HostFunctionName::GolemToolInvocationRejected,
            &DurableFunctionType::WriteLocal,
            OplogIndex::from_u64(7)
        )
        .expected_description(),
        format!(
            "Start {{ {} or {}, WriteLocal, request: Some(..), parent_start_index: Some(OplogIndex(7)) }}",
            HostFunctionName::GolemEntityInvoke,
            HostFunctionName::GolemToolInvocationRejected
        )
    );
}

fn entity_remove_retry_policy(entity: u64) -> OplogEntry {
    OplogEntry::RemoveRetryPolicy {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: Some(OplogIndex::from_u64(entity)),
        invocation_id: None,
        name: "replay-policy".to_string(),
    }
}

fn entity_remove_other_retry_policy(entity: u64) -> OplogEntry {
    OplogEntry::RemoveRetryPolicy {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: Some(OplogIndex::from_u64(entity)),
        invocation_id: None,
        name: "other-policy".to_string(),
    }
}

async fn assert_pending<T: std::fmt::Debug>(
    future: &mut std::pin::Pin<Box<impl Future<Output = T>>>,
    what: &str,
) {
    assert!(
        tokio::time::timeout(Duration::from_millis(50), future.as_mut())
            .await
            .is_err(),
        "{what} must stay parked"
    );
}

#[test]
async fn interleaved_positional_markers_are_consumed_only_by_the_recording_store() {
    // An entity body (Start 3) and its owner both remove retry policies while sharing the
    // cursor:
    //   [RecoverySucceeded(1), AgentInvocationStarted(2), Start(entity=3, parent 2),
    //    RemoveRetryPolicy(4, entity 3), Start(5, parent 3), End(5→6), CompletionDelivered(5→7),
    //    RemoveRetryPolicy(8), RemoveRetryPolicy(9, entity 3), RemoveRetryPolicy(10), End(3→11)]
    // The owner asks for its `RemoveRetryPolicy` first. It must not take the entity's marker at 4
    // (which would leave the entity reader to retain its own Start(5) and park forever at that
    // call's delivery marker): it parks until the entity consumed 4, retains 5 for the entity,
    // parks at 7 until the entity delivers 5, and only then receives 8. The same holds in the
    // other direction for the entity's `RemoveRetryPolicy` read behind the owner's marker at 8.
    let parent = OplogIndex::from_u64(2);
    let entity_start = rejected_tool_reconstruction_start(parent);
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        entity_start,
        entity_remove_retry_policy(3),
        start_with_parent(3),
        end_for(5, 44),
        delivered_for(5),
        remove_retry_policy(),
        entity_remove_other_retry_policy(3),
        remove_other_retry_policy(),
        end_for(3, 1),
    ])
    .await;
    enter_invocation(&rs).await;
    let mut entity_handle = claim_rejected_tool_reconstruction(&rs, parent).await;
    let mut reconstruction = entity_handle
        .take_historical_reconstruction()
        .expect("reconstruction guard");

    let mut owner_begin = Box::pin(rs.get_oplog_entry(None));
    assert_pending(&mut owner_begin, "the owner's RemoveRetryPolicy read").await;
    assert_eq!(
        rs.last_replayed_index(),
        OplogIndex::from_u64(3),
        "a parked positional reader must not advance past the other Store's marker"
    );

    let (idx, entry) = rs
        .get_oplog_entry(Some(OplogIndex::from_u64(3)))
        .await
        .unwrap();
    assert_eq!(idx, OplogIndex::from_u64(4));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));

    assert_pending(&mut owner_begin, "the owner's RemoveRetryPolicy read").await;
    assert_eq!(
        rs.last_replayed_index(),
        OplogIndex::from_u64(6),
        "the owner's reader retains the entity's Start(4), attaches End(5) and parks at the marker"
    );
    assert!(rs.has_unclaimed_retained_starts());

    let call = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(3),
        )
        .await
        .unwrap();
    assert_eq!(call.start_idx(), OplogIndex::from_u64(5));
    match rs.await_resolution(call).await.unwrap() {
        Resolution::Completed {
            end_idx,
            delivery_marker,
            ..
        } => {
            assert_eq!(end_idx, OplogIndex::from_u64(6));
            assert_eq!(delivery_marker, Some(OplogIndex::from_u64(7)));
        }
        other => panic!("expected the entity call to complete, got {other:?}"),
    }
    rs.await_completion_delivery(OplogIndex::from_u64(5), OplogIndex::from_u64(7), None)
        .await
        .unwrap()
        .acknowledge();

    let mut entity_end = Box::pin(rs.get_oplog_entry(Some(OplogIndex::from_u64(3))));
    assert_pending(&mut entity_end, "the entity's RemoveRetryPolicy read").await;

    let (idx, entry) = owner_begin.await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(8));
    assert!(matches!(
        entry,
        OplogEntry::RemoveRetryPolicy {
            entity_parent_start_index: None,
            ..
        }
    ));

    let (idx, entry) = entity_end.await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(9));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));

    let (idx, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(10));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));

    assert!(matches!(
        rs.await_resolution_outcome(entity_handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(11)
    ));
    reconstruction.body_settled();
    assert!(!rs.has_unclaimed_retained_starts());
}

#[test]
async fn positional_reader_rejects_marker_of_an_entity_body_nobody_reconstructs() {
    // [RecoverySucceeded(1), Start(2), End(2→3), RemoveRetryPolicy(4, entity 2), RemoveRetryPolicy(5)] — the entry at 4
    // claims to belong to an entity body rooted at 2, but 2 was claimed and resolved as an
    // ordinary call: no reconstruction will ever consume 4. Parking would hang replay, so the
    // owner's positional reader reports the divergence instead.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 42),
        entity_remove_retry_policy(2),
        remove_retry_policy(),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert!(matches!(
        rs.await_resolution(handle).await.unwrap(),
        Resolution::Completed { .. }
    ));

    let error = rs
        .get_oplog_entry(None)
        .await
        .expect_err("a marker of an unreconstructed entity body must be fatal");
    assert!(
        error.to_string().contains("can no longer consume it"),
        "unexpected error: {error}"
    );
}

#[test]
async fn positional_reader_waits_for_a_retained_entity_start_to_be_claimed() {
    // [RecoverySucceeded(1), Start(2), Start(entity=3), RemoveRetryPolicy(4, entity 3), End(2→5), End(3→6), RemoveRetryPolicy(7)] —
    // call 2's awaiter drained past the unclaimed entity Start(3) and retained it. The owner's
    // next positional read reaches the body entry at 4 while 3 is still unclaimed: the owner is
    // going to claim 3, so the reader waits rather than failing, and receives 7 once the entity
    // body consumed 4.
    let parent = OplogIndex::from_u64(2);
    let entity_start = rejected_tool_reconstruction_start(parent);
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        entity_start,
        anchored_remove_retry_policy(3),
        end_for(2, 42),
        end_for(3, 1),
        remove_retry_policy(),
    ])
    .await;
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let mut resolution = Box::pin(rs.await_resolution(handle));
    assert_pending(&mut resolution, "call 2's awaiter").await;
    assert!(rs.has_unclaimed_retained_starts());
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(3));

    let mut owner_read = Box::pin(rs.get_oplog_entry(None));
    assert_pending(&mut owner_read, "the owner's positional read").await;
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(3));

    let mut entity_handle = claim_rejected_tool_reconstruction(&rs, parent).await;
    let mut reconstruction = entity_handle
        .take_historical_reconstruction()
        .expect("reconstruction guard");
    let (idx, entry) = rs
        .get_oplog_entry(Some(OplogIndex::from_u64(3)))
        .await
        .unwrap();
    assert_eq!(idx, OplogIndex::from_u64(4));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));

    let (idx, entry) = owner_read.await.unwrap();
    assert_eq!(idx, OplogIndex::from_u64(7));
    assert!(matches!(
        entry,
        OplogEntry::RemoveRetryPolicy {
            entity_parent_start_index: None,
            ..
        }
    ));
    assert!(matches!(
        resolution.await.unwrap(),
        Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(5)
    ));
    assert!(matches!(
        rs.await_resolution_outcome(entity_handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(6)
    ));
    reconstruction.body_settled();
}

#[test]
async fn positional_reader_rejects_forward_body_owner_that_is_not_an_entity_start() {
    // The future Start at 3 is an ordinary monotonic-clock call, so no entity body can ever claim
    // it and consume the RemoveRetryPolicy attributed to it at 2. Treating every retainable future Start as an
    // entity owner would park this read forever instead of rejecting the orphaned attribution.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        anchored_remove_retry_policy(3),
        start_now(),
        end_for(3, 42),
        remove_retry_policy(),
    ])
    .await;

    let result = tokio::time::timeout(Duration::from_millis(100), rs.get_oplog_entry(None)).await;
    let error = result
        .expect("an ordinary future Start must not leave the positional reader parked")
        .expect_err("an entry attributed to a non-entity Start must be rejected");
    assert!(
        error.to_string().contains("can no longer consume it"),
        "unexpected error: {error}"
    );
}

#[test]
async fn invocation_boundary_rejects_unconsumed_entity_body_entry() {
    // [RecoverySucceeded(1), AgentInvocationStarted(2), Start(entity=3, parent 2), End(3→4),
    //  RemoveRetryPolicy(5, entity 3), AgentInvocationFinished(6)] — the entity body settled
    // without consuming its own marker at 5. Every entity body of the invocation has terminated
    // by the time the boundary reader runs, so nobody can consume 5 anymore: the walk must fail
    // instead of parking at it.
    let parent = OplogIndex::from_u64(2);
    let entity_start = rejected_tool_reconstruction_start(parent);
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        entity_start,
        end_for(3, 1),
        entity_remove_retry_policy(3),
        invocation_finished(),
    ])
    .await;
    enter_invocation(&rs).await;
    let mut handle = claim_rejected_tool_reconstruction(&rs, parent).await;
    let mut reconstruction = handle
        .take_historical_reconstruction()
        .expect("reconstruction guard");
    assert!(matches!(
        rs.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));
    reconstruction.body_settled();

    let error = read_invocation_finished(&rs)
        .await
        .expect_err("an unconsumed entity body entry at the boundary must be fatal");
    assert!(
        error.to_string().contains("without reconstructing"),
        "unexpected error: {error}"
    );
}

#[test]
fn head_owner_names_the_store_that_consumes_the_head() {
    use super::cursor::{HeadOwner, head_owner};

    let body = OplogIndex::from_u64(2);
    assert_eq!(head_owner(&start_now()), HeadOwner::Unattributed);
    assert_eq!(
        head_owner(&start_with_parent(2)),
        HeadOwner::ParentStart(body)
    );
    assert_eq!(head_owner(&remove_retry_policy()), HeadOwner::Agent);
    assert_eq!(
        head_owner(&anchored_remove_retry_policy(2)),
        HeadOwner::EntityBody(body)
    );
    assert_eq!(head_owner(&end_for(2, 1)), HeadOwner::Unattributed);
    assert_eq!(head_owner(&delivered_for(2)), HeadOwner::Unattributed);
}

/// Replays `[RecoverySucceeded(1), AgentInvocationStarted(2), entity Start(3, parent 2), body
/// entries..]` up to the state of a tool call whose completed reconstruction is claimed while its
/// supervisor has not drained the cursor yet: the entity `Start` is claimed ahead of the cursor,
/// nothing drained it yet, and the body is active.
async fn replay_with_undrained_reconstruction(
    body_entries: Vec<OplogEntry>,
) -> (
    ReplayState,
    ReplayCallHandle,
    crate::durable_host::concurrent::HistoricalReconstruction,
    Arc<InMemoryOplog>,
) {
    let parent = OplogIndex::from_u64(2);
    let entity_start = rejected_tool_reconstruction_start(parent);
    let mut entries = vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        entity_start,
    ];
    entries.extend(body_entries);
    let (rs, oplog) = replay_state_and_oplog_over(entries).await;
    enter_invocation(&rs).await;
    let mut handle = claim_rejected_tool_reconstruction(&rs, parent).await;
    let reconstruction = handle
        .take_historical_reconstruction()
        .expect("reconstruction guard");
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(2));
    (rs, handle, reconstruction, oplog)
}

fn spawn_start_claim(
    rs: &ReplayState,
    claim: StartClaim,
) -> tokio::task::JoinHandle<Result<ReplayStartClaimOutcome, WorkerExecutorError>> {
    let rs = rs.clone();
    tokio::spawn(async move { rs.claim_start_or_replay_end(claim).await })
}

/// Waits until claims of `rs` have started to wait for an active entity body `waits` times, and
/// fails if `claim` finishes first. The timeout only bounds a failure.
async fn wait_until_claim_parked<T>(
    rs: &ReplayState,
    claim: &mut tokio::task::JoinHandle<Result<T, WorkerExecutorError>>,
    waits: u64,
) {
    let parked = async {
        tokio::select! {
            outcome = &mut *claim => match outcome.unwrap() {
                Err(error) => panic!("the missing Start was decided too early: {error}"),
                Ok(_) => panic!("the missing Start was decided too early"),
            },
            () = rs.test_wait_for_claims_blocked_on_active_body(waits) => {}
        }
    };
    tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .expect("the claim did not wait for the active body");
}

async fn finished_claim<T>(
    claim: tokio::task::JoinHandle<Result<T, WorkerExecutorError>>,
) -> Result<T, WorkerExecutorError> {
    tokio::time::timeout(Duration::from_secs(5), claim)
        .await
        .expect("the blocked claim was not woken")
        .unwrap()
}

#[test]
async fn missing_start_claim_waits_while_an_active_body_owns_the_head_start() {
    // [RecoverySucceeded(1), AgentInvocationStarted(2), Start(entity=3), Start(4, parent 3), End(4→5), End(3→6)] — the primary claims
    // a clock call that was never recorded. Its head path consumes the claimed entity Start and
    // stops at the body's Start(4). The body is active, so the claim waits, and after the
    // reconstruction drained the cursor it reports the end of replay.
    let (rs, handle, mut reconstruction, _oplog) = replay_with_undrained_reconstruction(vec![
        start_with_parent(3),
        end_for(4, 1),
        end_for(3, 2),
    ])
    .await;
    let mut claim = spawn_start_claim(
        &rs,
        StartClaim::unowned(
            &HostFunctionName::WallClockNow,
            &DurableFunctionType::ReadLocal,
        ),
    );
    wait_until_claim_parked(&rs, &mut claim, 1).await;

    assert!(matches!(
        rs.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(6)
    ));
    assert!(matches!(
        finished_claim(claim).await.unwrap(),
        ReplayStartClaimOutcome::ReplayEnded
    ));
    reconstruction.body_settled();
}

#[test]
async fn blocked_claim_task_ends_when_the_owner_tasks_stop() {
    // [RecoverySucceeded(1), AgentInvocationStarted(2), Start(entity=3), Start(4, parent 3), End(4→5), End(3→6)] — a claim
    // task waits for the active body, as when executor shutdown drops the Store that replays.
    // Nothing drives the body afterwards, so only the stop of the owner's tasks can end the wait;
    // otherwise the owner's retirement never completes.
    let (rs, _handle, mut reconstruction, oplog) = replay_with_undrained_reconstruction(vec![
        start_with_parent(3),
        end_for(4, 1),
        end_for(3, 2),
    ])
    .await;
    let tasks = oplog.tasks.clone();
    let mut claim = tasks
        .spawn_metadata({
            let rs = rs.clone();
            async move {
                rs.claim_start_or_replay_end(StartClaim::unowned(
                    &HostFunctionName::WallClockNow,
                    &DurableFunctionType::ReadLocal,
                ))
                .await
            }
        })
        .unwrap();
    wait_until_claim_parked(&rs, &mut claim, 1).await;

    tokio::time::timeout(Duration::from_secs(5), tasks.stop_and_wait())
        .await
        .expect("a parked claim task kept the owner's retirement pending")
        .unwrap();
    assert!(matches!(
        claim.await.unwrap(),
        Err(WorkerExecutorError::Interrupted {
            kind: InterruptKind::Jump
        })
    ));
    reconstruction.body_settled();
}

#[test]
async fn missing_numbered_claim_waits_while_an_active_body_owns_the_head_entry() {
    // [RecoverySucceeded(1), AgentInvocationStarted(2), Start(entity=3), RemoveRetryPolicy(4, entity 3), End(3→5)] — the head is a positional entry
    // of the active body. The claim of a numbered call waits until the body consumed it, then
    // the entity terminal drains and the claim reports the end of replay.
    let (rs, handle, mut reconstruction, _oplog) =
        replay_with_undrained_reconstruction(vec![anchored_remove_retry_policy(3), end_for(3, 2)])
            .await;
    let mut claim = spawn_start_claim(
        &rs,
        StartClaim::unowned(
            &HostFunctionName::WallClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .with_invocation_id(Some(test_invocation_id(4))),
    );
    wait_until_claim_parked(&rs, &mut claim, 1).await;

    let (idx, _) = rs
        .get_oplog_entry(Some(OplogIndex::from_u64(3)))
        .await
        .unwrap();
    assert_eq!(idx, OplogIndex::from_u64(4));
    assert!(matches!(
        finished_claim(claim).await.unwrap(),
        ReplayStartClaimOutcome::ReplayEnded
    ));
    assert!(matches!(
        rs.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));
    reconstruction.body_settled();
}

#[test]
async fn missing_start_claim_is_divergence_when_the_owning_body_settles_without_consuming_it() {
    let (rs, _handle, mut reconstruction, _oplog) = replay_with_undrained_reconstruction(vec![
        start_with_parent(3),
        end_for(4, 1),
        end_for(3, 2),
    ])
    .await;
    let mut claim = spawn_start_claim(
        &rs,
        StartClaim::unowned(
            &HostFunctionName::WallClockNow,
            &DurableFunctionType::ReadLocal,
        ),
    );
    wait_until_claim_parked(&rs, &mut claim, 1).await;

    reconstruction.body_settled();
    let error = match finished_claim(claim).await {
        Err(error) => error,
        Ok(_) => panic!("a settled body's unconsumed head must not hide the missing Start"),
    };
    assert_eq!(
        divergence_of(&error).oplog_index,
        OplogIndex::from_u64(4),
        "missing replay claim must be strict divergence at the unconsumed Start: {error}"
    );
}

#[test]
async fn missing_start_claim_retains_a_top_level_sibling_start_while_a_body_is_active() {
    // [RecoverySucceeded(1), AgentInvocationStarted(2), Start(entity=3), Start(4, top level), End(4), End(3)] — an active body exists,
    // and the head is another top-level call of the primary. The claim retains that sibling for
    // its owner and reaches the replay target.
    let (rs, _handle, mut reconstruction, _oplog) = replay_with_undrained_reconstruction(vec![
        wait_for_start(300_000_000, Some(2)),
        end_for(4, 1),
        end_for(3, 2),
    ])
    .await;
    let claim = spawn_start_claim(
        &rs,
        StartClaim::unowned(
            &HostFunctionName::WallClockNow,
            &DurableFunctionType::ReadLocal,
        ),
    );
    assert!(matches!(
        finished_claim(claim).await.unwrap(),
        ReplayStartClaimOutcome::ReplayEnded
    ));
    assert!(rs.has_unclaimed_retained_starts());
    reconstruction.body_settled();
}

#[test]
async fn missing_start_claim_of_the_owning_body_does_not_wait_on_its_own_head() {
    // The body itself claims a call that it never recorded while its own entry is at the head.
    // Nothing but the body can consume that entry, so the claim is decided at once.
    let (rs, _handle, mut reconstruction, _oplog) =
        replay_with_undrained_reconstruction(vec![anchored_remove_retry_policy(3), end_for(3, 2)])
            .await;
    let claim = spawn_start_claim(
        &rs,
        StartClaim::owned(
            &HostFunctionName::WallClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(3),
        ),
    );
    assert!(
        finished_claim(claim).await.is_err(),
        "a body must not wait for itself to consume its own head"
    );
    reconstruction.body_settled();
}

#[test]
fn nearest_active_body_prefers_the_innermost_active_body() {
    use super::cursor::nearest_active_body;

    let i = OplogIndex::from_u64;
    // Body 2 encloses scope 3 and the nested entity 6; entity 6 encloses scope 7; scope 4
    // belongs to body 5, which already settled. Each record names its parent.
    let parents = HashMap::from([
        (i(3), i(2)),
        (i(6), i(3)),
        (i(7), i(6)),
        (i(8), i(7)),
        (i(4), i(5)),
        (i(5), i(1)),
    ]);
    let parent_of = |index: OplogIndex| parents.get(&index).copied();

    let active = HashSet::from([i(2), i(6)]);
    let nearest = |index| nearest_active_body(i(index), &active, parent_of);
    assert_eq!(nearest(2), Some(i(2)));
    assert_eq!(nearest(3), Some(i(2)));
    assert_eq!(nearest(6), Some(i(6)));
    assert_eq!(nearest(7), Some(i(6)));
    assert_eq!(nearest(8), Some(i(6)));
    assert_eq!(nearest(4), None);
    assert_eq!(nearest(1), None);

    // After the outer body settles, the nested entity still encloses its own scopes.
    let active = HashSet::from([i(6)]);
    assert_eq!(nearest_active_body(i(8), &active, parent_of), Some(i(6)));
    assert_eq!(nearest_active_body(i(3), &active, parent_of), None);
}

#[test]
fn missing_start_waits_for_the_body_enclosing_the_head_unless_it_issued_the_claim() {
    use super::cursor::missing_start_waits_for;

    let i = OplogIndex::from_u64;
    assert_eq!(missing_start_waits_for(Some(i(2)), None, false), Some(i(2)));
    assert_eq!(
        missing_start_waits_for(Some(i(2)), Some(i(6)), false),
        Some(i(2))
    );
    assert_eq!(missing_start_waits_for(Some(i(2)), Some(i(2)), false), None);
    assert_eq!(missing_start_waits_for(Some(i(2)), None, true), None);
    assert_eq!(missing_start_waits_for(None, None, false), None);
}

#[test]
async fn missing_start_claim_waits_while_a_scope_of_an_active_body_owns_the_head() {
    // [RecoverySucceeded(1), AgentInvocationStarted(2), Start(entity=3), Start(scope 4, parent 3), Start(5, parent 4), End(5→6),
    //  End(4→7), End(3→8)] — the body claimed its scope Start(4), so the head is the child
    // Start(5). It names the scope, not the entity, as its parent; the claim still waits for the
    // body that encloses the scope.
    let (rs, handle, mut reconstruction, oplog) = replay_with_undrained_reconstruction(vec![
        start_with_parent(3),
        start_with_parent(4),
        end_for(5, 1),
        end_for(4, 2),
        end_for(3, 3),
    ])
    .await;
    let scope = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(3),
        )
        .await
        .unwrap();
    assert_eq!(scope.start_idx(), OplogIndex::from_u64(4));
    oplog.reads.lock().unwrap().clear();

    let mut claim = spawn_start_claim(
        &rs,
        StartClaim::unowned(
            &HostFunctionName::WallClockNow,
            &DurableFunctionType::ReadLocal,
        ),
    );
    wait_until_claim_parked(&rs, &mut claim, 1).await;
    // The owner of the head is resolved from the claimed scope, not by reading the scope Start
    // or the entity Start again.
    let reads = oplog.reads.lock().unwrap().clone();
    assert!(
        reads.iter().all(|index| *index > OplogIndex::from_u64(4)),
        "the parked claim read already consumed ancestors: {reads:?}"
    );

    assert!(matches!(
        rs.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(8)
    ));
    assert!(matches!(
        finished_claim(claim).await.unwrap(),
        ReplayStartClaimOutcome::ReplayEnded
    ));
    drop(scope);
    reconstruction.body_settled();
}

#[test]
async fn missing_start_claim_from_a_scope_of_the_owning_body_does_not_wait_on_its_own_head() {
    // As above, but the body itself claims a call under its scope that it never recorded.
    let (rs, _handle, mut reconstruction, _oplog) = replay_with_undrained_reconstruction(vec![
        start_with_parent(3),
        start_with_parent(4),
        end_for(5, 1),
        end_for(4, 2),
        end_for(3, 3),
    ])
    .await;
    let _scope = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(3),
        )
        .await
        .unwrap();
    let claim = spawn_start_claim(
        &rs,
        StartClaim::owned(
            &HostFunctionName::WallClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(4),
        ),
    );
    assert!(
        finished_claim(claim).await.is_err(),
        "a body must not wait for itself to consume the head under its own scope"
    );
    reconstruction.body_settled();
}

#[test]
async fn missing_custom_invocation_claim_waits_while_an_active_body_owns_the_head() {
    // The guest starts a custom durable invocation whose Start was never recorded while the
    // completed reconstruction has not drained the body's Start(4). Nothing is buffered at the
    // head, as after a positional read: the claim classifies the head from its own scan and
    // waits for the body.
    let (rs, handle, mut reconstruction, _oplog) = replay_with_undrained_reconstruction(vec![
        start_with_parent(3),
        end_for(4, 1),
        end_for(3, 2),
    ])
    .await;
    rs.cursor.state.lock().await.replay_buffer.clear();
    let mut claim = tokio::spawn({
        let rs = rs.clone();
        async move {
            rs.claim_custom_start_for_store(
                &HostFunctionName::Custom("missing-custom".to_string()),
                &DurableFunctionType::WriteRemote,
                None,
                test_invocation_id(99),
                false,
            )
            .await
        }
    });
    wait_until_claim_parked(&rs, &mut claim, 1).await;

    assert!(matches!(
        rs.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));
    assert!(matches!(
        finished_claim(claim).await.unwrap(),
        CustomStartClaimOutcome::ReplayEnded
    ));
    reconstruction.body_settled();
}

#[test]
async fn missing_start_claim_of_a_nested_entity_waits_while_the_enclosing_body_owns_the_head() {
    // [RecoverySucceeded(1), AgentInvocationStarted(2), Start(entity A=3), Start(4, parent 3), Start(entity C=5, parent 3), End(4→6),
    //  End(5→7), End(3→8)] — body A invoked the nested entity C. Both reconstructions are
    // claimed, and nothing drained A's Start(4) at the head. C claims a call that was never recorded while A's Start(4) is
    // at the head. C is another Store than A, so the claim waits until A's reconstruction drained
    // the cursor, and then reports the end of replay.
    let parent = OplogIndex::from_u64(2);
    let outer_start = rejected_tool_reconstruction_start(parent);
    let nested_parent = OplogIndex::from_u64(3);
    let nested_start = rejected_tool_reconstruction_start(nested_parent);
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        outer_start,
        start_with_parent(3),
        nested_start,
        end_for(4, 1),
        end_for(5, 2),
        end_for(3, 3),
    ])
    .await;
    enter_invocation(&rs).await;
    let mut outer = claim_rejected_tool_reconstruction(&rs, parent).await;
    let mut outer_reconstruction = outer
        .take_historical_reconstruction()
        .expect("outer reconstruction guard");
    let mut nested = claim_rejected_tool_reconstruction(&rs, nested_parent).await;
    assert_eq!(nested.start_idx(), OplogIndex::from_u64(5));
    let mut nested_reconstruction = nested
        .take_historical_reconstruction()
        .expect("nested reconstruction guard");
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(3));

    let mut claim = spawn_start_claim(
        &rs,
        StartClaim::owned(
            &HostFunctionName::WallClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(5),
        ),
    );
    wait_until_claim_parked(&rs, &mut claim, 1).await;

    assert!(matches!(
        rs.await_resolution_outcome(outer).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(8)
    ));
    assert!(matches!(
        finished_claim(claim).await.unwrap(),
        ReplayStartClaimOutcome::ReplayEnded
    ));
    assert!(matches!(
        rs.await_resolution_outcome(nested).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));
    nested_reconstruction.body_settled();
    outer_reconstruction.body_settled();
}

#[test]
async fn missing_start_claim_waits_for_a_nested_entity_after_the_outer_body_settles() {
    // [RecoverySucceeded(1), AgentInvocationStarted(2), Start(entity A=3), Start(entity C=4, parent 3), Start(scope S=5, parent 4),
    //  Start(6, parent 5), End(6→7), End(5→8), End(4→9), End(3→10)] — C claimed its scope S, so
    // the head is the child Start(6). A's body settled, C's body is still active. The claim
    // waits for C, which encloses the head through S, and resolves C from the claims the cursor
    // holds, without reading S or C again.
    let outer_parent = OplogIndex::from_u64(2);
    let outer_start = rejected_tool_reconstruction_start(outer_parent);
    let nested_parent = OplogIndex::from_u64(3);
    let nested_start = rejected_tool_reconstruction_start(nested_parent);
    let (rs, oplog) = replay_state_and_oplog_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        outer_start,
        nested_start,
        start_with_parent(4),
        start_with_parent(5),
        end_for(6, 1),
        end_for(5, 2),
        end_for(4, 3),
        end_for(3, 4),
    ])
    .await;
    enter_invocation(&rs).await;
    let mut outer = claim_rejected_tool_reconstruction(&rs, outer_parent).await;
    let mut outer_reconstruction = outer
        .take_historical_reconstruction()
        .expect("outer reconstruction guard");
    let mut nested = claim_rejected_tool_reconstruction(&rs, nested_parent).await;
    assert_eq!(nested.start_idx(), OplogIndex::from_u64(4));
    let mut nested_reconstruction = nested
        .take_historical_reconstruction()
        .expect("nested reconstruction guard");
    let scope = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(4),
        )
        .await
        .unwrap();
    assert_eq!(scope.start_idx(), OplogIndex::from_u64(5));
    outer_reconstruction.body_settled();
    oplog.reads.lock().unwrap().clear();

    let mut claim = spawn_start_claim(
        &rs,
        StartClaim::unowned(
            &HostFunctionName::WallClockNow,
            &DurableFunctionType::ReadLocal,
        ),
    );
    wait_until_claim_parked(&rs, &mut claim, 1).await;
    let reads = oplog.reads.lock().unwrap().clone();
    assert!(
        reads.iter().all(|index| *index > OplogIndex::from_u64(5)),
        "the parked claim read already consumed ancestors: {reads:?}"
    );

    assert!(matches!(
        rs.await_resolution_outcome(outer).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(10)
    ));
    assert!(matches!(
        finished_claim(claim).await.unwrap(),
        ReplayStartClaimOutcome::ReplayEnded
    ));
    drop(scope);
    assert!(matches!(
        rs.await_resolution_outcome(nested).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { .. })
    ));
    nested_reconstruction.body_settled();
}

/// `[RecoverySucceeded(1), AgentInvocationStarted(2), Start(entity=3), RemoveRetryPolicy(4, entity 3),
/// custom root Start(5, parent), End(5→6), End(3→7)]`: the tool body records a positional entry and
/// then a root custom invocation.
async fn replay_with_body_entry_before_custom_root(
    custom_root_parent: Option<u64>,
) -> (
    ReplayState,
    ReplayCallHandle,
    crate::durable_host::concurrent::HistoricalReconstruction,
    tokio::task::JoinHandle<Result<ReplayStartClaimOutcome, WorkerExecutorError>>,
) {
    let (rs, handle, reconstruction, _oplog) = replay_with_undrained_reconstruction(vec![
        anchored_remove_retry_policy(3),
        custom_start("entity-custom-root", 1, custom_root_parent, 7),
        custom_end(5, 1),
        end_for(3, 2),
    ])
    .await;
    let mut claim = spawn_start_claim(
        &rs,
        StartClaim::unowned(
            &HostFunctionName::WallClockNow,
            &DurableFunctionType::ReadLocal,
        ),
    );
    wait_until_claim_parked(&rs, &mut claim, 1).await;

    // The body consumes its positional entry, which wakes the parked claim.
    let (idx, _) = rs
        .get_oplog_entry(Some(OplogIndex::from_u64(3)))
        .await
        .unwrap();
    assert_eq!(idx, OplogIndex::from_u64(4));
    (rs, handle, reconstruction, claim)
}

#[test]
async fn missing_start_claim_keeps_waiting_on_a_custom_root_of_the_active_body() {
    // The body's root custom invocation records the entity Start as its parent. When the woken
    // claim runs again, that custom Start is at the head and still belongs to the active body,
    // so the claim waits a second time instead of reporting a divergence.
    let (rs, handle, mut reconstruction, mut claim) =
        replay_with_body_entry_before_custom_root(Some(3)).await;
    wait_until_claim_parked(&rs, &mut claim, 2).await;

    let custom = rs
        .claim_custom_start_for_store(
            &HostFunctionName::Custom("entity-custom-root".to_string()),
            &DurableFunctionType::ReadRemote,
            Some(OplogIndex::from_u64(3)),
            test_invocation_id(7),
            false,
        )
        .await
        .unwrap();
    assert!(matches!(custom, CustomStartClaimOutcome::Claimed(_)));
    assert!(matches!(
        rs.await_resolution_outcome(handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(7)
    ));
    assert!(matches!(
        finished_claim(claim).await.unwrap(),
        ReplayStartClaimOutcome::ReplayEnded
    ));
    reconstruction.body_settled();
}

#[test]
async fn missing_start_claim_retains_a_top_level_custom_root_after_the_body_entry() {
    // The same oplog with a custom root that records no parent is a top-level invocation of the
    // primary: when the woken claim runs again, it retains that sibling for its owner and reaches
    // the replay target.
    let (rs, _handle, mut reconstruction, claim) =
        replay_with_body_entry_before_custom_root(None).await;
    assert!(matches!(
        finished_claim(claim).await.unwrap(),
        ReplayStartClaimOutcome::ReplayEnded
    ));
    assert!(rs.has_unclaimed_retained_starts());
    reconstruction.body_settled();
}

#[test]
async fn admission_refusal_probe_preserves_repeated_calls_across_delivery() {
    let numbered_start = || {
        let mut entry = start_with_parent(3);
        let OplogEntry::Start { invocation_id, .. } = &mut entry else {
            unreachable!()
        };
        *invocation_id = Some(test_invocation_id(7));
        entry
    };
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        with_invocation_id(start_now(), 2, 1),
        numbered_start(),
        end_for(4, 41),
        delivered_for(4),
        numbered_start(),
        end_for(7, 42),
        delivered_for(7),
        end_for(3, 43),
    ])
    .await;
    enter_invocation(&rs).await;
    let root = claim_anchored(&rs, 2, 1).await;
    let claim = StartClaim::owned(
        &HostFunctionName::MonotonicClockNow,
        &DurableFunctionType::ReadLocal,
        OplogIndex::from_u64(3),
    )
    .with_invocation_id(Some(test_invocation_id(7)));
    let ReplayStartClaimOutcome::Claimed { handle: first, .. } = rs
        .claim_start_for_store(claim.clone(), false)
        .await
        .unwrap()
    else {
        panic!("first recorded occurrence must be claimed");
    };
    rs.await_resolution(first).await.unwrap();
    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(4), OplogIndex::from_u64(6), None)
        .await
        .unwrap();
    let position = rs.last_replayed_index();
    assert!(
        !rs.has_unclaimed_start_before(
            claim
                .clone()
                .with_invocation_id(Some(test_invocation_id(8))),
            OplogIndex::from_u64(10),
        )
        .await
        .unwrap()
    );
    assert!(
        tokio::time::timeout(
            Duration::from_secs(1),
            rs.has_unclaimed_start_before(claim.clone(), OplogIndex::from_u64(10),)
        )
        .await
        .expect("visibility must not wait on the delivery gate")
        .unwrap()
    );
    assert!(
        !rs.has_unclaimed_start_before(claim.clone(), OplogIndex::from_u64(7))
            .await
            .unwrap()
    );
    assert_eq!(rs.last_replayed_index(), position);
    barrier.acknowledge();
    let ReplayStartClaimOutcome::Claimed { handle: second, .. } = rs
        .claim_start_for_store(claim.clone(), false)
        .await
        .unwrap()
    else {
        panic!("second recorded occurrence must be claimed");
    };
    assert_eq!(second.start_idx(), OplogIndex::from_u64(7));
    assert!(
        !rs.has_unclaimed_start_before(claim, OplogIndex::from_u64(10))
            .await
            .unwrap()
    );
    rs.await_resolution(second).await.unwrap();
    rs.await_completion_delivery(OplogIndex::from_u64(7), OplogIndex::from_u64(9), None)
        .await
        .unwrap()
        .acknowledge();
    rs.await_resolution(root).await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn positional_admission_refusal_preserves_records_and_delivery_gates() {
    use golem_common::model::oplog::payload::types::{
        SerializableToolAdmissionRefusal, SerializableToolPositionalRequest,
    };
    let owner = OplogIndex::from_u64(2);
    for records in [
        vec![],
        vec![anchored_remove_retry_policy(2)],
        vec![
            anchored_remove_retry_policy(2),
            anchored_remove_retry_policy(2),
        ],
    ] {
        let mut entries = vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_now(),
            start_with_parent(2),
            end_for(3, 41),
            delivered_for(3),
        ];
        entries.extend(records.clone());
        let terminal = OplogIndex::from_u64(entries.len() as u64 + 1);
        entries.push(end_for(2, 43));
        let positional_records = records
            .iter()
            .enumerate()
            .filter(|(_, entry)| !matches!(entry, OplogEntry::Start { .. }))
            .collect::<Vec<_>>();
        let rs = replay_state_over(entries).await;
        let root = rs
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        let child = rs
            .claim_owned_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
                owner,
            )
            .await
            .unwrap();
        rs.await_resolution(child).await.unwrap();
        let barrier = rs
            .await_completion_delivery(OplogIndex::from_u64(3), OplogIndex::from_u64(5), None)
            .await
            .unwrap();
        let position = rs.last_replayed_index();
        let operation = crate::durable_host::tool::operation::tests::replay_operation(2);
        let refusal = SerializableToolAdmissionRefusal::BeforePositional {
            request: SerializableToolPositionalRequest::RemoveRetryPolicy,
        };
        operation.install_recorded_admission_refusal(refusal.clone(), terminal);
        if records.is_empty() {
            let error = tokio::time::timeout(
                Duration::from_secs(1),
                rs.get_oplog_entry_or_replay_end_with_admission(
                    Some(owner),
                    None,
                    Some((
                        operation.clone(),
                        SerializableToolPositionalRequest::RemoveRetryPolicy,
                    )),
                ),
            )
            .await
            .expect("refusal must not wait for the delivery held by its caller")
            .unwrap_err();
            assert!(crate::durable_host::is_tool_attachment_live_admission_rejection(&error));
            assert_eq!(rs.last_replayed_index(), position);
            barrier.acknowledge();
        } else {
            let replay = rs.clone();
            let pending_operation = operation.clone();
            let mut pending = tokio::spawn(async move {
                replay
                    .get_oplog_entry_or_replay_end_with_admission(
                        Some(owner),
                        None,
                        Some((
                            pending_operation,
                            SerializableToolPositionalRequest::RemoveRetryPolicy,
                        )),
                    )
                    .await
            });
            assert!(
                tokio::time::timeout(Duration::from_millis(25), &mut pending)
                    .await
                    .is_err()
            );
            assert_eq!(operation.observed_admission_refusal(), None);
            barrier.acknowledge();
            let crate::durable_host::PositionalRead::Entry(index, entry) =
                pending.await.unwrap().unwrap()
            else {
                panic!("recorded positional event must win");
            };
            assert_eq!(
                index,
                OplogIndex::from_u64(6 + positional_records[0].0 as u64)
            );
            assert_eq!(entry, persisted_entry(positional_records[0].1));
            for (ordinal, expected) in positional_records.iter().skip(1) {
                let crate::durable_host::PositionalRead::Entry(index, entry) = rs
                    .get_oplog_entry_or_replay_end_with_admission(
                        Some(owner),
                        None,
                        Some((
                            operation.clone(),
                            SerializableToolPositionalRequest::RemoveRetryPolicy,
                        )),
                    )
                    .await
                    .unwrap()
                else {
                    panic!("repeated positional event must win");
                };
                assert_eq!(index, OplogIndex::from_u64(6 + *ordinal as u64));
                assert_eq!(entry, persisted_entry(expected));
            }
            // Only a later, absent demand can reproduce the refusal.
            assert_eq!(operation.observed_admission_refusal(), None);
            let error = rs
                .get_oplog_entry_or_replay_end_with_admission(
                    Some(owner),
                    None,
                    Some((
                        operation.clone(),
                        SerializableToolPositionalRequest::RemoveRetryPolicy,
                    )),
                )
                .await
                .unwrap_err();
            assert!(crate::durable_host::is_tool_attachment_live_admission_rejection(&error));
        }
        assert_eq!(operation.observed_admission_refusal(), Some(refusal));
        rs.await_resolution(root).await.unwrap();
    }
}

#[test]
#[test_r::timeout("30s")]
async fn admission_refusal_rechecks_competing_claims_behind_delivery() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        end_for(3, 41),
        delivered_for(3),
        start_with_parent(2),
        end_for(6, 42),
        delivered_for(6),
        end_for(2, 43),
    ])
    .await;
    let root = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let first = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    rs.await_resolution(first).await.unwrap();
    let barrier = rs
        .await_completion_delivery(OplogIndex::from_u64(3), OplogIndex::from_u64(5), None)
        .await
        .unwrap();
    let claim = StartClaim::owned(
        &HostFunctionName::MonotonicClockNow,
        &DurableFunctionType::ReadLocal,
        OplogIndex::from_u64(2),
    );
    let refusal =
        golem_common::model::oplog::payload::types::SerializableToolAdmissionRefusal::BeforeStart {
            initiating_function: "clock".to_string(),
            claim: desert_rust::serialize(&claim, Vec::new()).unwrap(),
        };
    let operation = crate::durable_host::tool::operation::tests::replay_operation(2);
    operation.install_recorded_admission_refusal(refusal.clone(), OplogIndex::from_u64(9));
    assert_eq!(operation.observed_admission_refusal(), None);
    let mut contenders = Vec::new();
    for _ in 0..2 {
        let (missed, miss) = oneshot::channel();
        *rs.cursor.retained_claim_miss.lock().unwrap() = Some(missed);
        let replay = rs.clone();
        let operation = operation.clone();
        let claim = claim.clone().with_abandoned_host_internal_calls(true);
        contenders.push(tokio::spawn(async move {
            replay
                .claim_start_for_store_with_admission(
                    claim,
                    false,
                    |_, _| {},
                    Some((operation, "clock".to_string())),
                )
                .await
        }));
        miss.await.unwrap();
    }
    barrier.acknowledge();
    let mut claimed = None;
    let mut refused = 0;
    for contender in contenders {
        match contender.await.unwrap() {
            Ok(ReplayStartClaimOutcome::Claimed { handle, .. }) => {
                assert_eq!(handle.start_idx(), OplogIndex::from_u64(6));
                assert!(claimed.replace(handle).is_none());
            }
            Err(error) => {
                assert!(
                    crate::durable_host::is_tool_attachment_live_admission_rejection(&error),
                    "{error}"
                );
                refused += 1;
            }
            _ => panic!("recorded call or refusal expected"),
        }
    }
    assert_eq!(refused, 1);
    assert_eq!(operation.observed_admission_refusal(), Some(refusal));
    rs.await_resolution(claimed.unwrap()).await.unwrap();
    rs.await_completion_delivery(OplogIndex::from_u64(6), OplogIndex::from_u64(8), None)
        .await
        .unwrap()
        .acknowledge();
    rs.await_resolution(root).await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn disposal_refusal_without_collection_preserves_recorded_calls() {
    use golem_common::model::durable_stream::{
        LocalStreamId, SessionStreamRole, StreamBindingRecord, StreamEndpointSide,
        StreamRecordReference, StreamRegistrationInvocation,
    };
    use golem_common::model::oplog::attachment::{
        ToolAttachmentId, ToolAttachmentSlot, ToolAttachmentTerminal,
    };
    use golem_common::model::oplog::payload::types::{
        SerializableToolAdmissionRefusal, SerializableToolPositionalRequest,
    };
    for (demand, input) in [
        "none",
        "early-collection",
        "start",
        "positional",
        "wrong-function",
        "dropped-delivery",
    ]
    .into_iter()
    .flat_map(|demand| [false, true].map(|input| (demand, input)))
    {
        let mut child = start_with_parent(2);
        let OplogEntry::Start { invocation_id, .. } = &mut child else {
            unreachable!()
        };
        *invocation_id = Some(test_invocation_id(7));
        let mut entries = vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_named(HostFunctionName::GolemEntityInvoke),
            child,
            end_for(3, 41),
        ];
        if demand != "wrong-function" {
            entries.push(delivered_for(3));
            if input {
                entries.push(guest_consumer_observation_of(0, 2));
            }
        }
        entries.push(end_for(2, 43));
        let terminal = OplogIndex::from_u64(entries.len() as u64);
        let (rs, _) = disposal_replay_state_over(entries).await;
        let root = rs
            .claim_concurrent_start(
                &HostFunctionName::GolemEntityInvoke,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        let operation = crate::durable_host::tool::operation::tests::replay_operation(2);
        let refusal = if input {
            SerializableToolAdmissionRefusal::BeforeDurableInputDisposal {
                session: StreamRegistrationInvocation::Local(uuid::Uuid::from_u128(502).into()),
                binding: Box::new(StreamBindingRecord {
                    transport_stream_id: 1,
                    source: StreamRecordReference::Local(LocalStreamId(OplogIndex::from_u64(2))),
                    role: SessionStreamRole::Input,
                }),
                direction: SessionStreamRole::Input,
                side: StreamEndpointSide::Consumer,
            }
        } else {
            SerializableToolAdmissionRefusal::BeforeAttachmentDisposal {
                attachment: ToolAttachmentId {
                    creation_start: OplogIndex::from_u64(2),
                    slot: ToolAttachmentSlot::Stdout,
                },
                terminal: ToolAttachmentTerminal::HostResourceExhausted,
            }
        };
        operation.install_recorded_admission_refusal(refusal.clone(), terminal);
        let early_collection = operation.reject_missing_replay_admission(&refusal);
        tokio::pin!(early_collection);
        if demand == "early-collection" {
            assert!(futures::poll!(&mut early_collection).is_pending());
        }
        assert_eq!(
            rs.disposal_admission_refusal(&operation).await.unwrap(),
            None
        );
        let claim = StartClaim::owned(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .with_invocation_id(Some(test_invocation_id(7)));
        if demand == "wrong-function" {
            let wrong = StartClaim::owned(
                &HostFunctionName::WallClockNow,
                &DurableFunctionType::ReadLocal,
                OplogIndex::from_u64(2),
            )
            .with_invocation_id(Some(test_invocation_id(7)));
            let error = rs
                .claim_start_for_store_with_admission(
                    wrong,
                    false,
                    |_, _| {},
                    Some((operation.clone(), "wrong-clock".into())),
                )
                .await
                .err()
                .expect("a different real call must diverge before the disposal boundary");
            assert!(!crate::durable_host::is_tool_attachment_live_admission_rejection(&error));
            assert_eq!(operation.observed_admission_refusal(), None);
            continue;
        }
        let ReplayStartClaimOutcome::Claimed { handle, .. } = rs
            .claim_start_for_store_with_admission(
                claim.clone(),
                false,
                |_, _| {},
                Some((operation.clone(), "clock".into())),
            )
            .await
            .unwrap()
        else {
            panic!("recorded call must win")
        };
        rs.await_resolution(handle).await.unwrap();
        assert_eq!(
            rs.disposal_admission_refusal(&operation).await.unwrap(),
            None,
            "the guest delivery must still happen"
        );
        let delivery = rs
            .await_completion_delivery(OplogIndex::from_u64(3), OplogIndex::from_u64(5), None)
            .await
            .unwrap();
        assert_eq!(
            rs.disposal_admission_refusal(&operation).await.unwrap(),
            None
        );
        let observer = rs.await_disposal_admission_refusal(operation.clone());
        tokio::pin!(observer);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut observer)
                .await
                .is_err()
        );
        let next_demand = rs.claim_start_for_store_with_admission(
            claim.clone(),
            false,
            |_, _| {},
            Some((operation.clone(), "clock".into())),
        );
        tokio::pin!(next_demand);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut next_demand)
                .await
                .is_err()
        );
        assert_eq!(operation.observed_admission_refusal(), None);
        let delivery = if input {
            delivery.acknowledge();
            let stream = rs
                .await_stream_observation(OplogIndex::from_u64(6))
                .await
                .unwrap();
            assert_eq!(
                rs.disposal_admission_refusal(&operation).await.unwrap(),
                None
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(25), &mut observer)
                    .await
                    .is_err()
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(25), &mut next_demand)
                    .await
                    .is_err()
            );
            assert_eq!(operation.observed_admission_refusal(), None);
            stream
        } else {
            delivery
        };
        if demand == "dropped-delivery" {
            drop(delivery);
            let error = observer.await;
            assert!(
                error
                    .to_string()
                    .contains("dropped before the recorded guest-delivery boundary"),
                "{error}"
            );
            assert!(!crate::durable_host::is_tool_attachment_live_admission_rejection(&error));
            assert!(next_demand.await.is_err());
            assert_eq!(operation.observed_admission_refusal(), None);
            continue;
        }
        delivery.acknowledge();
        assert!(crate::durable_host::is_tool_attachment_live_admission_rejection(&observer.await));
        if demand == "early-collection" {
            assert!(
                crate::durable_host::is_tool_attachment_live_admission_rejection(
                    &early_collection.await.unwrap_err()
                )
            );
        }
        assert!(next_demand.await.is_err());
        let error = match demand {
            "none" | "early-collection" => {
                rs.await_disposal_admission_refusal(operation.clone()).await
            }
            "start" => rs
                .claim_start_for_store_with_admission(
                    claim,
                    false,
                    |_, _| {},
                    Some((operation.clone(), "clock".into())),
                )
                .await
                .err()
                .expect("new demand must observe owner refusal"),
            "positional" => rs
                .get_oplog_entry_or_replay_end_with_admission(
                    Some(OplogIndex::from_u64(2)),
                    None,
                    Some((
                        operation.clone(),
                        SerializableToolPositionalRequest::RemoveRetryPolicy,
                    )),
                )
                .await
                .expect_err("new positional demand must observe owner refusal"),
            _ => unreachable!(),
        };
        assert!(
            crate::durable_host::is_tool_attachment_live_admission_rejection(&error),
            "{error}"
        );
        assert_eq!(
            operation.observed_admission_refusal(),
            Some(refusal.clone())
        );
        rs.await_resolution(root).await.unwrap();
    }
}

#[test]
#[test_r::timeout("30s")]
async fn disposal_refusal_without_collection_preserves_nested_calls() {
    use golem_common::model::oplog::attachment::{
        ToolAttachmentId, ToolAttachmentSlot, ToolAttachmentTerminal,
    };
    use golem_common::model::oplog::payload::types::SerializableToolAdmissionRefusal;
    for wrong_function in [false, true] {
        let mut child = start_with_parent(3);
        let OplogEntry::Start { invocation_id, .. } = &mut child else {
            unreachable!()
        };
        *invocation_id = Some(test_invocation_id(7));
        let entries = vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_named(HostFunctionName::GolemEntityInvoke),
            start_with_parent(2),
            child,
            end_for(4, 41),
            delivered_for(4),
            end_for(3, 42),
            delivered_for(3),
            end_for(2, 43),
        ];
        let terminal = OplogIndex::from_u64(entries.len() as u64);
        let (rs, _) = disposal_replay_state_over(entries).await;
        let root = rs
            .claim_concurrent_start(
                &HostFunctionName::GolemEntityInvoke,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        let parent = rs
            .claim_owned_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
                OplogIndex::from_u64(2),
            )
            .await
            .unwrap();
        let operation = crate::durable_host::tool::operation::tests::replay_operation(2);
        let refusal = SerializableToolAdmissionRefusal::BeforeAttachmentDisposal {
            attachment: ToolAttachmentId {
                creation_start: OplogIndex::from_u64(2),
                slot: ToolAttachmentSlot::Stdout,
            },
            terminal: ToolAttachmentTerminal::HostResourceExhausted,
        };
        operation.install_recorded_admission_refusal(refusal.clone(), terminal);
        let claim = StartClaim::owned(
            &if wrong_function {
                HostFunctionName::WallClockNow
            } else {
                HostFunctionName::MonotonicClockNow
            },
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(3),
        )
        .with_invocation_id(Some(test_invocation_id(7)));
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            rs.claim_start_for_store_with_admission(
                claim.clone(),
                false,
                |_, _| {},
                Some((operation.clone(), "nested-call".into())),
            ),
        )
        .await
        .expect("the recorded ordinal must resolve or reject the nested claim");
        if wrong_function {
            let error = result
                .err()
                .expect("an outstanding recorded nested call still requires its exact identity");
            assert!(!crate::durable_host::is_tool_attachment_live_admission_rejection(&error));
            assert_eq!(operation.observed_admission_refusal(), None);
            continue;
        }
        let ReplayStartClaimOutcome::Claimed { handle, .. } = result.unwrap() else {
            panic!("recorded nested call must win")
        };
        assert_eq!(handle.start_idx(), OplogIndex::from_u64(4));
        assert_eq!(operation.observed_admission_refusal(), None);
        rs.await_resolution(handle).await.unwrap();
        rs.await_completion_delivery(OplogIndex::from_u64(4), OplogIndex::from_u64(6), None)
            .await
            .unwrap()
            .acknowledge();
        rs.await_resolution(parent).await.unwrap();
        rs.await_completion_delivery(OplogIndex::from_u64(3), OplogIndex::from_u64(8), None)
            .await
            .unwrap()
            .acknowledge();
        // No collection callback or observer ran. The nested demand itself must restore the
        // operation's refusal, even though its immediate parent is the completed stream call.
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            rs.claim_start_for_store_with_admission(
                claim,
                false,
                |_, _| {},
                Some((operation.clone(), "nested-call".into())),
            ),
        )
        .await
        .expect("a missing nested demand must not depend on a collection observer")
        .err()
        .expect("missing nested demand must observe recorded owner refusal");
        assert!(
            crate::durable_host::is_tool_attachment_live_admission_rejection(&error),
            "{error}"
        );
        assert_eq!(operation.observed_admission_refusal(), Some(refusal));
        rs.await_resolution(root).await.unwrap();
    }
}

#[test]
async fn admission_refusal_retires_only_terminal_less_claims() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        start_with_parent(2),
        start_with_parent(2),
        end_for(4, 42),
        end_for(2, 43),
    ])
    .await;
    let root = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    let unfinished = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    let finished = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    assert!(
        !rs.retire_incomplete_admission_claim(finished.start_idx())
            .await
            .unwrap()
    );
    assert!(
        rs.retire_incomplete_admission_claim(unfinished.start_idx())
            .await
            .unwrap()
    );
    assert!(
        !rs.cursor
            .state
            .lock()
            .await
            .starts
            .has_claim(unfinished.start_idx())
    );
    assert!(
        rs.retire_incomplete_admission_claim(OplogIndex::from_u64(99))
            .await
            .is_err()
    );
    rs.await_resolution(finished).await.unwrap();
    rs.await_resolution(root).await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn admission_refusal_reproduces_incomplete_scope_without_hiding_completed_scope() {
    use golem_common::model::oplog::payload::types::SerializableToolAdmissionRefusal;
    for completed in [false, true] {
        let mut entries = vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_now(),
            nested_batched_scope_start(2),
        ];
        if completed {
            entries.push(batched_scope_end(3));
        }
        entries.push(end_for(2, 43));
        let terminal = OplogIndex::from_u64(entries.len() as u64);
        let rs = replay_state_over(entries).await;
        let root = rs
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        let claim = StartClaim::scope(
            &HostFunctionName::Custom("<scope:batched-write>".into()),
            &DurableFunctionType::WriteRemote,
            Some(OplogIndex::from_u64(2)),
        );
        let ReplayStartClaimOutcome::Claimed { handle, .. } =
            rs.claim_start_for_store(claim, false).await.unwrap()
        else {
            panic!("scope must be claimed");
        };
        let operation = crate::durable_host::tool::operation::tests::replay_operation(2);
        let refusal = SerializableToolAdmissionRefusal::AtRecordedOplogEntry { index: 3 };
        operation.install_recorded_admission_refusal(refusal.clone(), terminal);
        let result = crate::durable_host::concurrent::reproduce_incomplete_start_refusal(
            Some(&operation),
            &rs,
            handle.start_idx(),
        )
        .await;
        if completed {
            result.unwrap();
            assert_eq!(operation.observed_admission_refusal(), None);
            rs.await_resolution(handle).await.unwrap();
        } else {
            assert!(
                crate::durable_host::is_tool_attachment_live_admission_rejection(
                    &result.unwrap_err()
                )
            );
            assert_eq!(operation.observed_admission_refusal(), Some(refusal));
        }
        rs.await_resolution(root).await.unwrap();
    }
}

fn wait_for_start(duration_in_nanos: u64, invocation_id: Option<u64>) -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: HostFunctionName::P3MonotonicClockWaitFor,
        invocation_id: invocation_id.map(test_invocation_id),
        observational_owner: None,
        request: Some(OplogPayload::Inline(Box::new(
            HostRequestMonotonicClockDuration { duration_in_nanos }.into(),
        ))),
        durable_function_type: DurableFunctionType::ReadLocal,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    }
}

async fn claimed(rs: &ReplayState, claim: StartClaim) -> ReplayCallHandle {
    match rs.claim_start_for_store(claim, false).await.unwrap() {
        ReplayStartClaimOutcome::Claimed { handle, .. } => handle,
        _ => panic!("the claim must find its Start"),
    }
}

fn wait_for_claim(invocation_id: Option<u64>) -> StartClaim {
    StartClaim::unowned(
        &HostFunctionName::P3MonotonicClockWaitFor,
        &DurableFunctionType::ReadLocal,
    )
    .with_invocation_id(invocation_id.map(test_invocation_id))
}

#[test]
async fn missing_start_claim_retains_the_start_of_a_sibling_recorded_before_a_crash() {
    // The guest made wait-for 1 and wait-for 2 concurrently, and only wait-for 2 recorded its
    // Start before the crash, with and without its End. Wait-for 1 claims first on replay.
    for sibling_end in [false, true] {
        let mut entries = vec![
            remove_retry_policy(),
            unpinned_invocation_started(),
            wait_for_start(300_000_000, Some(2)),
        ];
        if sibling_end {
            entries.push(end_for(3, 0));
        }
        let rs = replay_state_over(entries).await;
        enter_invocation(&rs).await;

        let outcome = rs.claim_start_or_replay_end(wait_for_claim(Some(1))).await;
        assert!(
            matches!(outcome, Ok(ReplayStartClaimOutcome::ReplayEnded)),
            "the missing Start of a crash prefix must end replay"
        );
        assert!(rs.has_unclaimed_retained_starts());

        let sibling = claimed(&rs, wait_for_claim(Some(2))).await;
        assert_eq!(sibling.start_idx(), OplogIndex::from_u64(3));
        assert!(!rs.has_unclaimed_retained_starts());
        if sibling_end {
            assert!(matches!(
                rs.await_resolution(sibling).await.unwrap(),
                Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(4)
            ));
        }
    }
}

#[test]
async fn missing_start_claim_does_not_depend_on_how_far_the_sibling_claimed() {
    // The sibling guest call (id 2) recorded a wait-for and a child under it with its own id
    // before the crash; guest call 1 recorded nothing. Call 1 ends replay whether or not the
    // sibling has already claimed its outer Start, and the sibling still claims both.
    let nested_wait_for = |invocation_id: DurableInvocationId| {
        let mut entry = wait_for_start(1, None);
        let OplogEntry::Start {
            parent_start_index,
            invocation_id: id,
            ..
        } = &mut entry
        else {
            unreachable!();
        };
        *parent_start_index = Some(OplogIndex::from_u64(3));
        *id = Some(invocation_id);
        entry
    };
    let nested_claim = || {
        StartClaim::owned(
            &HostFunctionName::P3MonotonicClockWaitFor,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(3),
        )
        .with_invocation_id(Some(test_invocation_id(2)))
    };
    for sibling_claimed_first in [false, true] {
        let rs = replay_state_over(vec![
            remove_retry_policy(),
            unpinned_invocation_started(),
            wait_for_start(300_000_000, Some(2)),
            nested_wait_for(test_invocation_id(2)),
            end_for(4, 0),
            end_for(3, 0),
        ])
        .await;
        enter_invocation(&rs).await;
        let sibling = if sibling_claimed_first {
            Some(claimed(&rs, wait_for_claim(Some(2))).await)
        } else {
            None
        };

        assert!(
            matches!(
                rs.claim_start_or_replay_end(wait_for_claim(Some(1))).await,
                Ok(ReplayStartClaimOutcome::ReplayEnded)
            ),
            "sibling_claimed_first = {sibling_claimed_first}"
        );

        let sibling = match sibling {
            Some(sibling) => sibling,
            None => claimed(&rs, wait_for_claim(Some(2))).await,
        };
        assert_eq!(sibling.start_idx(), OplogIndex::from_u64(3));
        let nested = claimed(&rs, nested_claim()).await;
        assert_eq!(nested.start_idx(), OplogIndex::from_u64(4));
        assert!(!rs.has_unclaimed_retained_starts());
    }

    // A child that carries an invocation id of its own under an ordinary call is not the
    // sibling guest call's to claim, whether its parent is still retained or already claimed.
    for sibling_claimed_first in [false, true] {
        let rs = replay_state_over(vec![
            remove_retry_policy(),
            unpinned_invocation_started(),
            wait_for_start(300_000_000, Some(2)),
            nested_wait_for(test_invocation_id(0)),
            end_for(4, 0),
            end_for(3, 0),
        ])
        .await;
        enter_invocation(&rs).await;
        let _sibling = if sibling_claimed_first {
            Some(claimed(&rs, wait_for_claim(Some(2))).await)
        } else {
            None
        };
        assert!(
            matches!(
                rs.claim_start_or_replay_end(wait_for_claim(Some(1))).await,
                Err(error) if divergence_of(&error).oplog_index == OplogIndex::from_u64(4)
            ),
            "sibling_claimed_first = {sibling_claimed_first}"
        );
    }
}

#[test]
async fn missing_start_claim_retains_the_observed_calls_of_a_sibling_custom_invocation() {
    // The sibling guest call (id 2) ran a custom durable invocation that observed a physical call,
    // which made a nested call, before the crash; guest call 1 recorded nothing.
    for sibling_claimed_first in [false, true] {
        let rs = replay_state_over(vec![
            remove_retry_policy(),
            unpinned_invocation_started(),
            custom_start("outer", 1, None, 2),
            observational_start_now(3, None),
            owned_start_now(4),
            end_for(5, 0),
            end_for(4, 0),
            custom_end(3, 10),
        ])
        .await;
        enter_invocation(&rs).await;
        let outer = HostFunctionName::Custom("outer".to_string());
        let claim_custom = || {
            claim_custom_start(
                &rs,
                &outer,
                &DurableFunctionType::ReadRemote,
                None,
                test_invocation_id(2),
            )
        };
        let sibling = if sibling_claimed_first {
            Some(claim_custom().await.unwrap())
        } else {
            None
        };

        assert!(
            matches!(
                rs.claim_start_or_replay_end(wait_for_claim(Some(1))).await,
                Ok(ReplayStartClaimOutcome::ReplayEnded)
            ),
            "sibling_claimed_first = {sibling_claimed_first}"
        );

        if sibling.is_none() {
            claim_custom().await.unwrap();
        }
        assert!(!rs.has_unclaimed_retained_starts());
    }
}

#[test]
async fn missing_start_claim_waits_for_the_body_of_a_retained_entity_invocation() {
    // The sibling guest call (id 2) dispatched a tool whose body recorded a positional entry
    // before the crash; guest call 1 recorded nothing. The body consumes its entry only after
    // its invocation is claimed, so the missing claim waits instead of reporting divergence.
    let mut entity_start = rejected_tool_reconstruction_start(OplogIndex::from_u64(3));
    let OplogEntry::Start { invocation_id, .. } = &mut entity_start else {
        unreachable!();
    };
    *invocation_id = Some(test_invocation_id(2));
    let rs = replay_state_over(vec![
        remove_retry_policy(),
        unpinned_invocation_started(),
        wait_for_start(300_000_000, Some(2)),
        entity_start,
        anchored_remove_retry_policy(4),
        end_for(4, 0),
        end_for(3, 0),
    ])
    .await;
    enter_invocation(&rs).await;

    let claim = spawn_start_claim(&rs, wait_for_claim(Some(1)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !claim.is_finished(),
        "the body entry of a retained entity invocation must not be divergence"
    );

    let _dispatch = claimed(&rs, wait_for_claim(Some(2))).await;
    let mut entity = claimed(
        &rs,
        StartClaim::tool_invocation(
            &HostFunctionName::GolemEntityInvoke,
            &HostFunctionName::GolemToolInvocationRejected,
            &DurableFunctionType::WriteLocal,
            OplogIndex::from_u64(3),
        )
        .with_invocation_id(Some(test_invocation_id(2))),
    )
    .await;
    assert_eq!(entity.start_idx(), OplogIndex::from_u64(4));
    let mut reconstruction = entity
        .take_historical_reconstruction()
        .expect("reconstruction guard");
    let (idx, _) = rs
        .get_oplog_entry(Some(OplogIndex::from_u64(4)))
        .await
        .unwrap();
    assert_eq!(idx, OplogIndex::from_u64(5));

    assert!(matches!(
        finished_claim(claim).await.unwrap(),
        ReplayStartClaimOutcome::ReplayEnded
    ));
    reconstruction.body_settled();
}

#[test]
async fn missing_start_claim_with_the_invocation_id_of_an_unclaimed_start_is_divergence() {
    // The Start that the claiming guest call recorded under its own invocation id names another
    // function: the guest call itself diverged.
    for retained in [false, true] {
        let rs = replay_state_over(vec![
            remove_retry_policy(),
            unpinned_invocation_started(),
            custom_start("recorded", 1, None, 1),
            wait_for_start(300_000_000, Some(2)),
            remove_retry_policy(),
        ])
        .await;
        enter_invocation(&rs).await;
        if retained {
            let Err(error) = rs.claim_start_or_replay_end(wait_for_claim(Some(3))).await else {
                panic!("a claim with no recorded Start must diverge");
            };
            assert_entry_divergence(
                &error,
                5,
                "RemoveRetryPolicy",
                HostFunctionName::P3MonotonicClockWaitFor,
            );
            assert!(rs.has_unclaimed_retained_starts());
        }

        let error = match rs
            .claim_start_or_replay_end(
                StartClaim::unowned(
                    &HostFunctionName::Custom("claimed".to_string()),
                    &DurableFunctionType::ReadRemote,
                )
                .with_invocation_id(Some(test_invocation_id(1))),
            )
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("a Start with the claim's own invocation id must not be retained"),
        };
        // The divergence names the recorded Start, whether it is retained or still ahead.
        assert_start_divergence(
            &error,
            3,
            HostFunctionName::Custom("recorded".to_string()),
            HostFunctionName::Custom("claimed".to_string()),
            &[StartIdentityField::FunctionName],
        );
    }
}

#[test]
async fn missing_start_claim_is_divergence_at_a_positional_entry_after_a_sibling_start() {
    let rs = replay_state_over(vec![
        remove_retry_policy(),
        unpinned_invocation_started(),
        wait_for_start(300_000_000, Some(2)),
        remove_retry_policy(),
    ])
    .await;
    enter_invocation(&rs).await;

    let error = match rs.claim_start_or_replay_end(wait_for_claim(Some(1))).await {
        Err(error) => error,
        Ok(_) => panic!("a positional entry of the claiming Store must not end replay"),
    };
    // The retained sibling Start is not the divergence; the positional entry behind it is.
    assert_entry_divergence(
        &error,
        4,
        "RemoveRetryPolicy",
        HostFunctionName::P3MonotonicClockWaitFor,
    );

    let sibling = claimed(&rs, wait_for_claim(Some(2))).await;
    assert_eq!(sibling.start_idx(), OplogIndex::from_u64(3));
}

#[test]
async fn concurrent_calls_claim_their_own_start_by_invocation_id_in_any_order() {
    // A completed 300 ms wait and a pending 600 s watchdog, recorded in guest call order.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        wait_for_start(300_000_000, Some(1)),
        wait_for_start(600_000_000_000, Some(2)),
        end_for(3, 0),
    ])
    .await;
    enter_invocation(&rs).await;

    // The watchdog's host task reaches its claim first.
    let watchdog = claimed(&rs, wait_for_claim(Some(2))).await;
    let nap = claimed(&rs, wait_for_claim(Some(1))).await;

    assert_eq!(watchdog.start_idx(), OplogIndex::from_u64(4));
    assert_eq!(nap.start_idx(), OplogIndex::from_u64(3));
}

#[test]
async fn calls_with_equal_requests_claim_their_own_start_by_invocation_id() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        unpinned_invocation_started(),
        wait_for_start(1_000_000_000, Some(1)),
        wait_for_start(1_000_000_000, Some(2)),
        end_for(3, 0),
    ])
    .await;
    enter_invocation(&rs).await;

    let second = claimed(&rs, wait_for_claim(Some(2))).await;
    let first = claimed(&rs, wait_for_claim(Some(1))).await;

    assert_eq!(second.start_idx(), OplogIndex::from_u64(4));
    assert_eq!(first.start_idx(), OplogIndex::from_u64(3));
}

#[test]
async fn a_call_without_invocation_id_never_claims_a_numbered_start() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        wait_for_start(300_000_000, Some(1)),
        wait_for_start(300_000_000, None),
    ])
    .await;

    let unnumbered = claimed(&rs, wait_for_claim(None)).await;

    assert_eq!(unnumbered.start_idx(), OplogIndex::from_u64(3));
}

#[test]
fn scope_claim_requires_the_recorded_invocation_id() {
    let scope_name = HostFunctionName::Custom("<scope:batched-write>".to_string());
    let scope_start = |invocation_id: Option<u64>| OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: scope_name.clone(),
        invocation_id: invocation_id.map(test_invocation_id),
        observational_owner: None,
        request: None,
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    };
    let claim = |invocation_id: Option<u64>| {
        StartClaim::scope(&scope_name, &DurableFunctionType::WriteRemote, None)
            .with_invocation_id(invocation_id.map(test_invocation_id))
    };

    assert!(claim(Some(1)).matches_start_identity(&scope_start(Some(1))));
    assert!(!claim(Some(1)).matches_start_identity(&scope_start(Some(2))));
    assert!(!claim(Some(1)).matches_start_identity(&scope_start(None)));
    assert!(!claim(None).matches_start_identity(&scope_start(Some(1))));
}

struct WalletComponentService {
    metadata: golem_service_base::model::component::Component,
    revisions: std::sync::Mutex<Vec<golem_common::model::component::ComponentRevision>>,
}

#[async_trait]
#[golem_async_trait::region_simple]
impl crate::services::component::ComponentService for WalletComponentService {
    async fn get(
        &self,
        _engine: &wasmtime::Engine,
        _component_id: ComponentId,
        _component_revision: golem_common::model::component::ComponentRevision,
    ) -> Result<
        (
            wasmtime::component::Component,
            golem_service_base::model::component::Component,
        ),
        WorkerExecutorError,
    > {
        unreachable!("wallet folding loads metadata, not a guest component")
    }

    async fn get_metadata(
        &self,
        component_id: ComponentId,
        forced_revision: Option<golem_common::model::component::ComponentRevision>,
    ) -> Result<golem_service_base::model::component::Component, WorkerExecutorError> {
        assert_eq!(component_id, self.metadata.id);
        let revision = forced_revision.expect("wallet folding must load the exact revision");
        self.revisions.lock().unwrap().push(revision);
        let mut metadata = self.metadata.clone();
        metadata.revision = revision;
        Ok(metadata)
    }

    async fn resolve_component(
        &self,
        _component_reference: String,
        _resolving_environment: EnvironmentId,
        _resolving_application: golem_common::model::application::ApplicationId,
        _resolving_account: golem_common::model::account::AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        unreachable!("wallet folding does not resolve a component name")
    }

    async fn all_cached_metadata(&self) -> Vec<golem_service_base::model::component::Component> {
        Vec::new()
    }

    async fn invalidate_all_metadata_for_environment(&self, _environment_id: EnvironmentId) {}
}

fn wallet_test_component(
    component_id: ComponentId,
    environment_id: EnvironmentId,
) -> golem_service_base::model::component::Component {
    golem_service_base::model::component::Component {
        id: component_id,
        revision: golem_common::model::component::ComponentRevision::INITIAL,
        environment_id,
        component_name: golem_common::model::component::ComponentName(
            "wallet-prefixes".to_string(),
        ),
        hash: golem_common::model::diff::Hash::empty(),
        application_id: golem_common::model::application::ApplicationId::new(),
        account_id: golem_common::model::account::AccountId::new(),
        account_email: golem_common::model::account::AccountEmail::new("test@golem"),
        application_name: golem_common::model::application::ApplicationName::try_from(
            "test-app".to_string(),
        )
        .unwrap(),
        environment_name: golem_common::model::environment::EnvironmentName::try_from("test-env")
            .unwrap(),
        component_size: 1,
        metadata: golem_common::model::component_metadata::ComponentMetadata::from_parts(
            golem_common::base_model::component_metadata::KnownExports {
                oplog_processor_interface: Some("golem:api/oplog-processor@1.5.0".to_string()),
                ..Default::default()
            },
            Vec::new(),
            Vec::new(),
            Default::default(),
        ),
        created_at: jiff::Timestamp::now(),
        wasm_hash: golem_common::model::diff::Hash::empty(),
        package_metadata: None,
        object_store_key: "wallet-prefixes".to_string(),
    }
}

#[test]
async fn owner_wallet_reconstructs_physical_prefixes_without_rewinding_live_state() {
    use crate::worker::owner_wallet::{OwnerWallet, WalletBaseline};
    use crate::worker::tasks::RuntimeAppendTasks;
    use golem_common::model::agent::ResolvedOwnerContext;
    use golem_common::model::component::ComponentRevision;

    let component_id = ComponentId::new();
    let environment_id = EnvironmentId::new();
    let owner = OwnedAgentId::new(environment_id, &AgentId::random_reserved());
    let metadata = wallet_test_component(component_id, environment_id);
    let components = Arc::new(WalletComponentService {
        metadata: metadata.clone(),
        revisions: std::sync::Mutex::new(Vec::new()),
    });
    let oplog = Arc::new(InMemoryOplog::new());
    let installed = stored_test_card(CardId::new());
    let derived = stored_test_card(CardId::new());
    let later = stored_test_card(CardId::new());
    for entry in [
        remove_retry_policy(),
        OplogEntry::card_installed(None, None, Box::new(installed.clone()), 1),
        start_now(),
        OplogEntry::card_expired(None, installed.card_id(), 2),
        OplogEntry::CardDerived {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            card: Box::new(derived.clone()),
            wallet_generation: 2,
            transfer_id: None,
        },
        OplogEntry::successful_update(
            ComponentRevision::new(1).unwrap(),
            1,
            None,
            Default::default(),
            None,
            None,
        ),
        OplogEntry::successful_update(
            ComponentRevision::new(2).unwrap(),
            1,
            None,
            Default::default(),
            None,
            None,
        ),
        start_now(),
        OplogEntry::card_installed(None, None, Box::new(later.clone()), 3),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let baseline = WalletBaseline::new(
        owner.clone(),
        ResolvedOwnerContext::OplogProcessor,
        components.clone(),
        &metadata,
        &golem_common::model::AgentStatusRecord::default(),
        None,
        Vec::new(),
    )
    .unwrap();
    let interest_index = Arc::new(crate::services::card_interest::CardInterestIndex::new());
    let wallet = OwnerWallet::new(
        baseline,
        Arc::new(RuntimeAppendTasks::default()),
        crate::worker::tasks::WorkerTasks::default(),
        Arc::new(tokio::sync::Mutex::new(())),
        interest_index.clone(),
    )
    .await
    .unwrap();
    wallet.activate_interest().await;
    assert!(oplog.reads.lock().unwrap().is_empty());
    let canonical = wallet.snapshot();
    let replay = ReplayState::new_for_owner(
        None,
        owner,
        oplog.clone(),
        DeletedRegions::from_regions([OplogRegion::from_range(4..=6)]),
        None,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        OplogIndex::from_u64(8),
        Some(wallet.clone()),
        false,
        ReplayOverlap::new(
            InvocationOverlap::Serial,
            [
                (
                    ComponentRevision::new(1).unwrap(),
                    InvocationOverlap::Serial,
                ),
                (
                    ComponentRevision::new(2).unwrap(),
                    InvocationOverlap::Serial,
                ),
            ]
            .into(),
        ),
    )
    .await
    .unwrap();
    let constructor_reads = oplog.reads.lock().unwrap().clone();
    let initial = wallet.latest_replay_receipt().result.await.unwrap();
    assert_eq!(initial.wallet.generation, 1);
    assert_eq!(*oplog.reads.lock().unwrap(), constructor_reads);
    let mut tx = replay.cursor.tx().await.unwrap();
    assert!(
        tx.try_get_oplog_entry_leaving_unclaimed_starts(|_| false)
            .await
            .unwrap()
            .is_none()
    );
    replay.cursor.finish_tx(tx);
    assert_eq!(
        wallet
            .latest_replay_receipt()
            .result
            .await
            .unwrap()
            .wallet
            .generation,
        1
    );
    let earlier_prefix = initial;
    assert_eq!(
        replay
            .try_get_oplog_entry(|_| true)
            .await
            .unwrap()
            .unwrap()
            .0,
        OplogIndex::from_u64(3)
    );
    let reads = oplog.reads.lock().unwrap().clone();
    let later_prefix = wallet.latest_replay_receipt().result.await.unwrap();
    assert_eq!(later_prefix.wallet.generation, 2);
    assert!(!later_prefix.wallet.cards.contains_key(&installed.card_id()));
    assert!(!later_prefix.wallet.cards.contains_key(&derived.card_id()));
    assert!(!later_prefix.wallet.cards.contains_key(&later.card_id()));
    assert_eq!(
        later_prefix.wallet.metadata.as_ref().unwrap().revision,
        ComponentRevision::new(2).unwrap()
    );
    assert_eq!(
        *components.revisions.lock().unwrap(),
        [ComponentRevision::new(2).unwrap()]
    );
    assert_eq!(earlier_prefix.wallet.generation, 1);
    assert_eq!(
        earlier_prefix.wallet.cards[&installed.card_id()].as_ref(),
        &installed
    );
    assert_eq!(
        earlier_prefix.wallet.metadata.as_ref().unwrap().revision,
        ComponentRevision::INITIAL
    );
    assert!(Arc::ptr_eq(&canonical, &wallet.snapshot()));
    assert_eq!(*oplog.reads.lock().unwrap(), reads);
    assert!(!reads.contains(&OplogIndex::from_u64(9)));
    let events = replay.take_new_replay_events();
    let projected = events
        .iter()
        .filter_map(|event| match event {
            ReplayEvent::Projected { receipt, .. } => Some(receipt.index),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(projected, [2, 4, 5, 7].map(OplogIndex::from_u64));
}

#[test]
async fn owner_wallet_selected_snapshot_excludes_earlier_effects_and_preserves_exact_derivation() {
    use crate::worker::owner_wallet::{OwnerWallet, WalletBaseline};
    use crate::worker::tasks::{RuntimeAppendTasks, WorkerTasks};
    use golem_common::model::agent::ResolvedOwnerContext;

    let metadata = wallet_test_component(ComponentId::new(), EnvironmentId::new());
    let owner_id = OwnedAgentId::new(metadata.environment_id, &AgentId::random_reserved());
    let before = stored_test_card(CardId::new());
    let selected = stored_test_card(CardId::new());
    let audit = stored_test_card(CardId::new());
    let oplog = Arc::new(InMemoryOplog::new());
    let mut status = golem_common::model::AgentStatusRecord::default();
    for entry in [
        remove_retry_policy(),
        OplogEntry::card_installed(None, None, Box::new(before.clone()), 1),
        OplogEntry::Snapshot {
            timestamp: Timestamp::now_utc(),
            data: OplogPayload::Inline(Box::new(Vec::new())),
            mime_type: "application/octet-stream".to_string(),
            active_cards: vec![selected.clone()],
            wallet_generation: 7,
            filesystem_snapshot: None,
            bootstrap: None,
            parked_invocations: 0,
        },
        start_now(),
        OplogEntry::CardDerived {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            card: Box::new(audit.clone()),
            wallet_generation: 7,
            transfer_id: None,
        },
        remove_retry_policy(),
    ] {
        if matches!(entry, OplogEntry::Snapshot { .. }) {
            status = crate::worker::status::update_status_with_new_entries(
                golem_common::model::agent::AgentMode::Durable,
                status,
                [(OplogIndex::from_u64(3), entry.clone())].into(),
                &Default::default(),
            )
            .unwrap()
            .unwrap();
        }
        oplog.add(entry).await.unwrap();
    }
    let baseline = WalletBaseline::new(
        owner_id.clone(),
        ResolvedOwnerContext::OplogProcessor,
        Arc::new(WalletComponentService {
            metadata: metadata.clone(),
            revisions: Default::default(),
        }),
        &metadata,
        &status,
        Some(OplogIndex::from_u64(3)),
        Vec::new(),
    )
    .unwrap();
    assert!(oplog.reads.lock().unwrap().is_empty());
    let interest_index = Arc::new(crate::services::card_interest::CardInterestIndex::new());
    let wallet = OwnerWallet::new(
        baseline,
        Arc::new(RuntimeAppendTasks::default()),
        WorkerTasks::default(),
        Arc::new(tokio::sync::Mutex::new(())),
        interest_index.clone(),
    )
    .await
    .unwrap();
    assert!(oplog.reads.lock().unwrap().is_empty());
    wallet.activate_interest().await;
    let replay = ReplayState::new_for_owner(
        None,
        owner_id,
        oplog.clone(),
        DeletedRegions::from_regions([OplogRegion::from_range(2..=3)]),
        Some(OplogIndex::from_u64(3)),
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        OplogIndex::from_u64(6),
        Some(wallet.clone()),
        false,
        ReplayOverlap::SERIAL,
    )
    .await
    .unwrap();
    assert_eq!(
        replay
            .try_get_oplog_entry(|_| true)
            .await
            .unwrap()
            .unwrap()
            .0,
        OplogIndex::from_u64(4)
    );
    let projection = wallet.latest_replay_receipt().result.await.unwrap();
    assert_eq!(projection.wallet.generation, 7);
    assert_eq!(projection.wallet.cards.len(), 1);
    assert_eq!(
        projection.wallet.cards[&selected.card_id()].as_ref(),
        &selected
    );
    assert!(!projection.wallet.cards.contains_key(&before.card_id()));
    replay.take_new_replay_events();
    let reads = oplog.reads.lock().unwrap().clone();
    assert!(
        wallet
            .recorded_derivation(OplogIndex::from_u64(4), None, &audit)
            .await
            .unwrap()
    );
    assert_eq!(*oplog.reads.lock().unwrap(), reads);
}

#[test]
async fn runtime_card_audits_use_physical_predecessors_independent_of_lookup_order_and_event_drain()
{
    use crate::worker::owner_wallet::{OwnerWallet, WalletBaseline};
    use crate::worker::tasks::RuntimeAppendTasks;
    use golem_common::model::agent::ResolvedOwnerContext;

    for conflict in -3..5 {
        let metadata = wallet_test_component(ComponentId::new(), EnvironmentId::new());
        let owner_id = OwnedAgentId::new(metadata.environment_id, &AgentId::random_reserved());
        let installed = stored_test_card(CardId::new());
        let first = stored_test_card(CardId::new());
        let second = stored_test_card(CardId::new());
        let parent = (conflict == -3).then_some(OplogIndex::from_u64(3));
        let audit = |card: &StoredCard| OplogEntry::CardDerived {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: parent,
            card: Box::new(card.clone()),
            wallet_generation: 1,
            transfer_id: None,
        };
        let mut entries = vec![remove_retry_policy(); 23];
        entries[10] = start_now();
        entries[11] = OplogEntry::card_installed(None, None, Box::new(installed.clone()), 1);
        entries[12] = end_for(11, 42);
        entries[13] = audit(&first);
        entries[16] = start_now();
        entries[18] = end_for(17, 43);
        entries[19] = audit(&second);
        entries[20] = OplogEntry::card_expired(None, installed.card_id(), 2);
        entries[22] = invocation_finished();
        match conflict {
            0 => entries[14] = entries[13].clone(),
            1 => {
                if let OplogEntry::CardDerived {
                    entity_parent_start_index,
                    ..
                } = &mut entries[13]
                {
                    *entity_parent_start_index = Some(OplogIndex::from_u64(3));
                }
            }
            2 => {
                if let OplogEntry::CardDerived { card, .. } = &mut entries[13]
                    && let StoredCard::Concrete(card) = card.as_mut()
                {
                    card.expires_at = Some(jiff::Timestamp::UNIX_EPOCH);
                }
            }
            3 => {
                if let OplogEntry::CardDerived {
                    wallet_generation, ..
                } = &mut entries[13]
                {
                    *wallet_generation = 0;
                }
            }
            _ => {}
        }
        let oplog = Arc::new(InMemoryOplog::new());
        for entry in entries {
            oplog.add(entry).await.unwrap();
        }
        let baseline = WalletBaseline::new(
            owner_id.clone(),
            ResolvedOwnerContext::OplogProcessor,
            Arc::new(WalletComponentService {
                metadata: metadata.clone(),
                revisions: Default::default(),
            }),
            &metadata,
            &golem_common::model::AgentStatusRecord::default(),
            None,
            Vec::new(),
        )
        .unwrap();
        let interest_index = Arc::new(crate::services::card_interest::CardInterestIndex::new());
        let wallet = OwnerWallet::new(
            baseline,
            Arc::new(RuntimeAppendTasks::default()),
            crate::worker::tasks::WorkerTasks::default(),
            Arc::new(tokio::sync::Mutex::new(())),
            interest_index.clone(),
        )
        .await
        .unwrap();
        wallet.activate_interest().await;
        let canonical = wallet.snapshot();
        let replay = ReplayState::new_for_owner(
            None,
            owner_id,
            oplog.clone(),
            DeletedRegions::default(),
            None,
            crate::durable_host::tool::operation::OwnerToolOperations::new(),
            OplogIndex::from_u64(23),
            Some(wallet.clone()),
            false,
            ReplayOverlap::SERIAL,
        )
        .await
        .unwrap();
        let mut consumption_error = None;
        let mut reconstruction = parent.map(|parent| {
            ReplayStarts::default().register_reconstruction(parent, Some(Arc::downgrade(&wallet)))
        });
        let reconstruction_hold = reconstruction.clone();
        while replay.last_replayed_index() < OplogIndex::from_u64(22) {
            let mut tx = replay.cursor.tx().await.unwrap();
            let (index, entry, _bytes) = tx.raw_read_next_oplog_entry().await.unwrap();
            let result = tx.commit_consumed_entry(index, &entry).await;
            replay.cursor.finish_tx(tx);
            if let Err(error) = result {
                consumption_error = Some(error);
                break;
            }
        }
        replay.take_new_replay_events_for(false);
        replay.take_new_replay_events_for(true);
        let reads = oplog.reads.lock().unwrap().clone();
        if conflict >= 0 {
            assert!(
                consumption_error.is_some()
                    || wallet
                        .recorded_derivation(
                            OplogIndex::from_u64(if conflict == 4 { 14 } else { 11 }),
                            None,
                            &first
                        )
                        .await
                        .is_err(),
                "conflict {conflict} was accepted"
            );
            assert_eq!(*oplog.reads.lock().unwrap(), reads);
            continue;
        }
        assert!(consumption_error.is_none());
        assert_eq!(
            wallet
                .latest_replay_receipt()
                .result
                .await
                .unwrap()
                .wallet
                .generation,
            2
        );
        for (start, card) in [(17, &second), (11, &first)] {
            if conflict <= -2 && start == 17 {
                continue;
            }
            assert!(
                wallet
                    .recorded_derivation(OplogIndex::from_u64(start), parent, card)
                    .await
                    .unwrap()
            );
            assert!(
                wallet
                    .recorded_derivation(OplogIndex::from_u64(start), parent, card)
                    .await
                    .is_err()
            );
            assert!(Arc::ptr_eq(&canonical, &wallet.snapshot()));
        }
        assert_eq!(*oplog.reads.lock().unwrap(), reads);
        let mut tx = replay.cursor.tx().await.unwrap();
        let (index, entry, _bytes) = tx.raw_read_next_oplog_entry().await.unwrap();
        assert!(matches!(entry, OplogEntry::AgentInvocationFinished { .. }));
        tx.commit_consumed_entry(index, &entry).await.unwrap();
        replay.cursor.finish_tx(tx);
        if let Some(reconstruction) = &mut reconstruction {
            reconstruction.body_settled();
            assert!(wallet.has_recorded_derivation(first.card_id()));
            assert!(wallet.has_recorded_derivation(second.card_id()));
        }
        drop(reconstruction);
        if parent.is_some() {
            assert!(wallet.has_recorded_derivation(first.card_id()));
            assert!(wallet.has_recorded_derivation(second.card_id()));
        }
        drop(reconstruction_hold);
        assert!(
            !wallet
                .recorded_derivation(OplogIndex::from_u64(11), None, &first)
                .await
                .unwrap()
        );
        // The end of an entity body removes all its audits. A close keeps a parent-less audit
        // that was not consumed; it is consumed once and the next close removes it.
        let second_kept = parent.is_none() && conflict <= -2;
        assert_eq!(
            wallet
                .recorded_derivation(OplogIndex::from_u64(17), None, &second)
                .await
                .unwrap(),
            second_kept
        );
        wallet.finish_replayed_invocation();
        assert!(!wallet.has_recorded_derivation(second.card_id()));
    }
}

#[test]
async fn failed_wallet_publication_poison_is_local_and_rebuild_retains_the_entry() {
    use crate::worker::owner_wallet::{
        OwnerWallet, WalletBaseline, WalletCommit, WalletPublicationFailure,
    };
    use crate::worker::tasks::RuntimeAppendTasks;
    use golem_common::model::agent::ResolvedOwnerContext;

    for retire in [false, true] {
        let metadata = wallet_test_component(ComponentId::new(), EnvironmentId::new());
        let owner_id = OwnedAgentId::new(metadata.environment_id, &AgentId::random_reserved());
        let oplog = Arc::new(InMemoryOplog::new());
        oplog.add(remove_retry_policy()).await.unwrap();
        let baseline = WalletBaseline::new(
            owner_id.clone(),
            ResolvedOwnerContext::OplogProcessor,
            Arc::new(WalletComponentService {
                metadata: metadata.clone(),
                revisions: Default::default(),
            }),
            &metadata,
            &golem_common::model::AgentStatusRecord::default(),
            None,
            Vec::new(),
        )
        .unwrap();
        let interest_index = Arc::new(crate::services::card_interest::CardInterestIndex::new());
        let owner = OwnerWallet::new(
            baseline.clone(),
            Arc::new(RuntimeAppendTasks::default()),
            crate::worker::tasks::WorkerTasks::default(),
            Arc::new(tokio::sync::Mutex::new(())),
            interest_index.clone(),
        )
        .await
        .unwrap();
        owner.activate_interest().await;
        let card = stored_test_card(CardId::new());
        owner.finish_replay_prefix();
        let dropped = WalletCommit::prepare(
            owner.lock_boundary().await.unwrap(),
            OplogEntry::card_installed(None, None, Box::new(card.clone()), 0),
        )
        .await
        .unwrap();
        let before_drop = owner.snapshot();
        assert!(!before_drop.cards.contains_key(&card.card_id()));
        dropped.validate_before_append().unwrap();
        drop(dropped);
        assert!(Arc::ptr_eq(&before_drop, &owner.snapshot()));
        assert_eq!(oplog.current_oplog_index().await, OplogIndex::INITIAL);
        let commit = WalletCommit::prepare(
            owner.lock_boundary().await.unwrap(),
            OplogEntry::card_installed(None, None, Box::new(card.clone()), 0),
        )
        .await
        .unwrap();
        commit.validate_before_append().unwrap();
        let index = oplog.add(commit.entry()).await.unwrap();
        oplog.commit(CommitLevel::Always).await.unwrap();

        let before_fault = owner.snapshot();
        if retire {
            owner.retire();
        } else {
            owner
                .publish(&before_fault, Arc::new(before_fault.as_ref().clone()))
                .unwrap();
        }
        let preserved = owner.snapshot();
        assert_eq!(
            commit.publish(),
            Err(if retire {
                WalletPublicationFailure::RetiredGeneration
            } else {
                WalletPublicationFailure::PredecessorChanged
            })
        );
        assert!(owner.validate_current().is_err());
        assert!(Arc::ptr_eq(&preserved, &owner.snapshot()));
        assert!(!owner.snapshot().cards.contains_key(&card.card_id()));
        drop(commit);

        let replacement = OwnerWallet::new(
            baseline,
            Arc::new(RuntimeAppendTasks::default()),
            crate::worker::tasks::WorkerTasks::default(),
            Arc::new(tokio::sync::Mutex::new(())),
            interest_index.clone(),
        )
        .await
        .unwrap();
        replacement.activate_interest().await;
        let replay = ReplayState::new_for_owner(
            None,
            owner_id,
            oplog.clone(),
            DeletedRegions::default(),
            None,
            crate::durable_host::tool::operation::OwnerToolOperations::new(),
            index,
            Some(replacement.clone()),
            false,
            ReplayOverlap::SERIAL,
        )
        .await
        .unwrap();
        assert!(replay.at_replay_tail());
        drop(replacement.lock_boundary().await.unwrap());
        replacement.validate_current().unwrap();
        assert_eq!(
            replacement.snapshot().cards[&card.card_id()].as_ref(),
            &card
        );
        assert_eq!(replacement.snapshot().generation, 1);
        assert_eq!(oplog.current_oplog_index().await, index);
        assert!(owner.publish(&preserved, preserved.clone()).is_err());
        replacement.validate_current().unwrap();
    }
}

#[test]
#[test_r::timeout("10s")]
async fn owner_boundary_admission_precedes_poll_and_drains_cancelled_acquisition() {
    use crate::worker::owner_wallet::{OwnerWallet, WalletBaseline};
    use crate::worker::tasks::RuntimeAppendTasks;
    use golem_common::model::agent::ResolvedOwnerContext;

    let metadata = wallet_test_component(ComponentId::new(), EnvironmentId::new());
    let owner_id = OwnedAgentId::new(metadata.environment_id, &AgentId::random_reserved());
    let oplog = InMemoryOplog::new();
    oplog.add(remove_retry_policy()).await.unwrap();
    let baseline = WalletBaseline::new(
        owner_id,
        ResolvedOwnerContext::OplogProcessor,
        Arc::new(WalletComponentService {
            metadata: metadata.clone(),
            revisions: Default::default(),
        }),
        &metadata,
        &golem_common::model::AgentStatusRecord::default(),
        None,
        Vec::new(),
    )
    .unwrap();
    for phase in 0..3 {
        let append_tasks = Arc::new(RuntimeAppendTasks::default());
        let boundary_lock = Arc::new(tokio::sync::Mutex::new(()));
        let interest_index = Arc::new(crate::services::card_interest::CardInterestIndex::new());
        let owner = OwnerWallet::new(
            baseline.clone(),
            append_tasks.clone(),
            crate::worker::tasks::WorkerTasks::default(),
            boundary_lock.clone(),
            interest_index.clone(),
        )
        .await
        .unwrap();
        owner.activate_interest().await;
        owner.finish_replay_prefix();
        let contention = if phase == 2 {
            Some(boundary_lock.lock_owned().await)
        } else {
            None
        };
        let mut captured = Box::pin({
            let transient = owner.clone();
            transient.lock_boundary()
        });
        let mut drain = Box::pin(append_tasks.seal_and_wait());
        assert!(futures::poll!(drain.as_mut()).is_pending());
        assert!(owner.lock_boundary().await.is_err());
        match phase {
            0 => drop(captured),
            1 => {
                let boundary = captured.await.unwrap();
                assert!(futures::poll!(drain.as_mut()).is_pending());
                drop(boundary);
            }
            2 => {
                assert!(futures::poll!(captured.as_mut()).is_pending());
                drop(captured);
            }
            _ => unreachable!(),
        }
        drain.await;
        drop(contention);
    }
}

async fn bootstrap_cursor_over(
    oplog: &Arc<InMemoryOplog>,
    skip_through: u64,
    target: u64,
    tail: BootstrapTail,
) -> ReplayState {
    ReplayState::new_for_bootstrap(
        None,
        test_agent_id(),
        oplog.clone() as Arc<dyn Oplog>,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        &DeletedRegions::default(),
        OplogIndex::from_u64(skip_through),
        OplogIndex::from_u64(target),
        tail,
        false,
    )
    .await
    .expect("failed to build bootstrap cursor")
}

async fn oplog_of(entries: Vec<OplogEntry>) -> Arc<InMemoryOplog> {
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in entries {
        oplog.add(entry).await.unwrap();
    }
    oplog
}

/// The history `[RecoverySucceeded, resolution 2..=3, now 4..=5, resolution 6..=7]`, whose
/// bootstrap block is the `now` call at `4..=5`.
fn history_with_bootstrap_block() -> Vec<OplogEntry> {
    vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_resolution(),
        end_for(2, 5),
        start_now(),
        end_for(4, 42),
        start_resolution(),
        end_for(6, 7),
    ]
}

async fn claim_and_resolve(rs: &ReplayState, name: HostFunctionName) -> (u64, u64) {
    let handle = rs
        .claim_concurrent_start(&name, &DurableFunctionType::ReadLocal)
        .await
        .unwrap();
    let start = u64::from(handle.start_idx());
    match rs.await_resolution(handle).await.unwrap() {
        Resolution::Completed { end_idx, .. } => (start, u64::from(end_idx)),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
async fn strict_bootstrap_cursor_replays_its_block_after_history_that_the_main_cursor_replays_later()
 {
    let oplog = oplog_of(history_with_bootstrap_block()).await;
    let main = test_replay_state(
        test_agent_id(),
        oplog.clone() as Arc<dyn Oplog>,
        DeletedRegions::default(),
        None,
    )
    .await
    .unwrap();
    let main_position = main.last_replayed_index();
    oplog.reads.lock().unwrap().clear();
    let bootstrap = bootstrap_cursor_over(&oplog, 3, 5, BootstrapTail::Strict).await;

    let claimed = claim_and_resolve(&bootstrap, HostFunctionName::MonotonicClockNow).await;
    bootstrap.ensure_bootstrap_consumed().await.unwrap();
    assert_eq!(
        *oplog.reads.lock().unwrap(),
        [4, 5].map(OplogIndex::from_u64)
    );

    assert_eq!(claimed, (4, 5));
    assert!(bootstrap.at_replay_tail());
    assert!(!bootstrap.is_live_published());
    assert!(
        bootstrap
            .cursor
            .pending_replay_events
            .lock()
            .unwrap()
            .is_empty(),
        "a bootstrap cursor records no replay events, not even ReplayFinished"
    );
    assert_eq!(main.last_replayed_index(), main_position);
    assert!(main.has_replay_remaining());
    assert_eq!(
        claim_and_resolve(&main, HostFunctionName::MonotonicClockResolution).await,
        (2, 3)
    );
}

#[test]
async fn strict_bootstrap_cursor_diverges_on_a_durable_call_after_its_block() {
    let oplog = oplog_of(history_with_bootstrap_block()).await;
    let bootstrap = bootstrap_cursor_over(&oplog, 3, 5, BootstrapTail::Strict).await;
    let memory = replay_linear_memory();
    claim_and_resolve(&bootstrap, HostFunctionName::MonotonicClockNow).await;

    let outcome = bootstrap
        .claim_start_or_replay_end(StartClaim::unowned(
            &HostFunctionName::MonotonicClockResolution,
            &DurableFunctionType::ReadLocal,
        ))
        .await
        .unwrap();
    let switched = bootstrap.finish_bootstrap_replay().await;

    assert!(matches!(outcome, ReplayStartClaimOutcome::ReplayEnded));
    assert!(matches!(
        switched,
        Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
    ));
    assert!(!bootstrap.is_live_published());
    assert_eq!(memory.reconciliation_grant_bytes(1), 2);
}

#[test]
async fn strict_bootstrap_cursor_diverges_on_an_unconsumed_block() {
    let oplog = oplog_of(history_with_bootstrap_block()).await;
    let unconsumed = bootstrap_cursor_over(&oplog, 3, 5, BootstrapTail::Strict).await;
    let empty = bootstrap_cursor_over(&oplog, 1, 1, BootstrapTail::Strict).await;

    assert!(matches!(
        unconsumed.ensure_bootstrap_consumed().await,
        Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
    ));
    assert!(empty.at_replay_tail());
    assert!(
        !empty.is_live_published(),
        "an exhausted bootstrap cursor does not publish live at construction"
    );
    empty.ensure_bootstrap_consumed().await.unwrap();
}

#[test]
async fn live_bootstrap_cursor_replays_a_partial_block_then_goes_live_locally() {
    let oplog = oplog_of(history_with_bootstrap_block()).await;
    let main = test_replay_state(
        test_agent_id(),
        oplog.clone() as Arc<dyn Oplog>,
        DeletedRegions::default(),
        None,
    )
    .await
    .unwrap();
    let main_position = main.last_replayed_index();
    let bootstrap = bootstrap_cursor_over(&oplog, 3, 5, BootstrapTail::Live).await;
    let memory = replay_linear_memory();

    let claimed = claim_and_resolve(&bootstrap, HostFunctionName::MonotonicClockNow).await;
    let outcome = bootstrap
        .claim_start_or_replay_end(StartClaim::unowned(
            &HostFunctionName::MonotonicClockResolution,
            &DurableFunctionType::ReadLocal,
        ))
        .await
        .unwrap();
    let switched = bootstrap.finish_bootstrap_replay().await.unwrap();

    assert_eq!(claimed, (4, 5));
    assert!(matches!(outcome, ReplayStartClaimOutcome::ReplayEnded));
    assert_eq!(switched, Some(OplogIndex::from_u64(5)));
    assert!(bootstrap.is_live_published());
    assert!(
        bootstrap
            .cursor
            .pending_replay_events
            .lock()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        memory.reconciliation_grant_bytes(1),
        2,
        "the live switch of a bootstrap cursor leaves the linear memory in replay"
    );
    assert_eq!(main.last_replayed_index(), main_position);
    assert!(!main.is_live_published());
}

/// The core initializer of a never-live owner that makes a durable call after its recorded
/// block reaches the end of its history: the bootstrap cursor ends the replay with
/// `Interrupted { NeverLive }` and does not publish Live, so the call never executes.
#[test]
async fn never_live_bootstrap_cursor_ends_at_its_tail_without_going_live() {
    let oplog = oplog_of(history_with_bootstrap_block()).await;
    let bootstrap = ReplayState::new_for_bootstrap(
        None,
        test_agent_id(),
        oplog.clone() as Arc<dyn Oplog>,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        &DeletedRegions::default(),
        OplogIndex::from_u64(3),
        OplogIndex::from_u64(5),
        BootstrapTail::Live,
        true,
    )
    .await
    .expect("failed to build bootstrap cursor");

    let claimed = claim_and_resolve(&bootstrap, HostFunctionName::MonotonicClockNow).await;
    let outcome = bootstrap
        .claim_start_or_replay_end(StartClaim::unowned(
            &HostFunctionName::MonotonicClockResolution,
            &DurableFunctionType::ReadLocal,
        ))
        .await
        .unwrap();
    let switched = bootstrap.finish_bootstrap_replay().await;

    assert_eq!(claimed, (4, 5));
    assert!(matches!(outcome, ReplayStartClaimOutcome::ReplayEnded));
    assert!(
        matches!(
            switched,
            Err(WorkerExecutorError::Interrupted {
                kind: InterruptKind::NeverLive
            })
        ),
        "{switched:?}"
    );
    assert!(!bootstrap.is_live_published());
}

#[test]
fn unclosed_abandoned_starts_diverge_at_the_lowest_open_index() {
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 1));
    for order in [[12, 9, 6, 3, 5], [3, 5, 6, 9, 12], [9, 3, 12, 5, 6]] {
        let mut abandoned = AbandonedStarts::default();
        for index in order {
            abandoned.record_start(
                OplogIndex::from_u64(index),
                HostFunctionName::MonotonicClockNow,
                None,
            );
        }
        abandoned
            .record_terminal(OplogIndex::from_u64(3), OplogIndex::from_u64(4), "End")
            .unwrap();

        let error = abandoned.finish(&owned_agent_id).unwrap_err();

        let WorkerExecutorError::UnexpectedOplogEntry { divergence } = error else {
            panic!("expected a replay divergence, got {error}");
        };
        assert_eq!(divergence.oplog_index, OplogIndex::from_u64(5));
        assert!(
            divergence
                .actual
                .to_string()
                .contains("at 5 (MonotonicClockNow), 6"),
            "the unclosed Starts are listed in index order: {}",
            divergence.actual
        );
    }
}

fn invocation_settled_for(invocation_id: golem_common::model::InvocationId) -> OplogEntry {
    OplogEntry::agent_invocation_settled(invocation_id, 0)
}

fn other_invocation_id() -> golem_common::model::InvocationId {
    uuid::Uuid::from_u128(2).into()
}

/// A `MonotonicClockNow` `Start` recorded by the guest call `ordinal` of the invocation whose
/// `AgentInvocationStarted` is at `anchor`.
fn anchored_start(anchor: u64, ordinal: u64) -> OplogEntry {
    let mut entry = start_now();
    let OplogEntry::Start { invocation_id, .. } = &mut entry else {
        unreachable!();
    };
    *invocation_id = Some(DurableInvocationId::new(
        OplogIndex::from_u64(anchor),
        ordinal,
    ));
    entry
}

#[test]
async fn stopped_settlement_covers_buffered_work_before_tracker_installation() {
    let (owner, oplog) = cursor::open_primary_oplog("stopped-installation-gap").await;
    cursor::append(
        &oplog,
        vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            invocation_started(unpinned_wallet_pin()),
        ],
    )
    .await;
    let target = oplog.current_oplog_index().await;
    oplog.add(anchored_start(2, 0)).await.unwrap();
    let replay = ReplayState::new_for_owner(
        None,
        owner,
        oplog.clone(),
        DeletedRegions::new(),
        None,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        target,
        None,
        false,
        ReplayOverlap::SERIAL,
    )
    .await
    .unwrap();
    assert_eq!(replay.replay_target(), target);
    assert!(
        replay
            .has_open_calls_of(target, replayed_invocation_id())
            .await
            .unwrap()
    );
    oplog.add(end_for(3, 42)).await.unwrap();
    assert!(
        !replay
            .has_open_calls_of(target, replayed_invocation_id())
            .await
            .unwrap()
    );
    assert_eq!(replay.replay_target(), target);
}

#[test]
async fn stopped_settlement_requires_terminals_of_the_exact_recorded_owner() {
    let (owner, oplog) = cursor::open_primary_oplog("stopped-settlement").await;
    cursor::append(
        &oplog,
        vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            invocation_started(unpinned_wallet_pin()),
            custom_start("scope", 1, None, 0),
            invocation_started_for(other_invocation_id(), unpinned_wallet_pin()),
            anchored_start(4, 0),
            custom_end(3, 1),
            observational_start_now(3, None),
        ],
    )
    .await;
    let replay = test_replay_state(owner.clone(), oplog.clone(), DeletedRegions::new(), None)
        .await
        .unwrap();
    let anchor = OplogIndex::from_u64(2);
    assert!(
        replay
            .has_open_calls_of(anchor, replayed_invocation_id())
            .await
            .unwrap(),
        "a terminal on a custom scope does not end a call observationally owned by it"
    );

    oplog.add(custom_end(7, 0)).await.unwrap();
    assert!(
        !replay
            .has_open_calls_of(anchor, replayed_invocation_id())
            .await
            .unwrap(),
        "the sibling's still-open call must not hold this invocation"
    );
    assert!(
        replay
            .has_open_calls_of(OplogIndex::from_u64(4), other_invocation_id())
            .await
            .unwrap()
    );

    oplog.add(owned_start_now(7)).await.unwrap();
    assert!(
        replay
            .has_open_calls_of(anchor, replayed_invocation_id())
            .await
            .unwrap(),
        "new buffered work keeps its historical parent's owner"
    );
    oplog.add(cancelled_for(9)).await.unwrap();
    assert!(
        !replay
            .has_open_calls_of(anchor, replayed_invocation_id())
            .await
            .unwrap()
    );
    assert!(
        replay
            .has_open_calls_of(anchor, other_invocation_id())
            .await
            .unwrap(),
        "an anchor with the wrong invocation id is not a proof"
    );

    let replacement = test_replay_state(owner, oplog, DeletedRegions::new(), None)
        .await
        .unwrap();
    assert!(
        !replacement
            .has_open_calls_of(anchor, replayed_invocation_id())
            .await
            .unwrap()
    );
    assert!(
        replay
            .has_open_calls_of(anchor, replayed_invocation_id())
            .await
            .unwrap(),
        "a replaced generation cannot certify the current horizon"
    );
}

#[test]
async fn stopped_settlement_fails_closed_on_an_unknown_owner() {
    let (owner, oplog) = cursor::open_primary_oplog("unknown-owner").await;
    cursor::append(
        &oplog,
        vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            invocation_started(unpinned_wallet_pin()),
            owned_start_now(1),
            custom_end(3, 0),
        ],
    )
    .await;
    let replay = test_replay_state(owner, oplog, DeletedRegions::new(), None)
        .await
        .unwrap();
    assert!(
        replay
            .has_open_calls_of(OplogIndex::from_u64(2), replayed_invocation_id())
            .await
            .unwrap(),
        "a terminal does not make an unresolved owner safe"
    );
}

#[test]
async fn a_cancel_request_counts_for_late_work_only_when_it_precedes_the_settlement() {
    let id = |n: u128| -> golem_common::model::InvocationId { uuid::Uuid::from_u128(n).into() };
    let [before, after, never, terminal_only, reverted] = [11, 12, 13, 14, 15].map(id);
    let request = |id| OplogEntry::invocation_cancel_requested(id, None);
    let (owner, oplog) = cursor::open_primary_oplog("late-cancel-request").await;
    cursor::append(
        &oplog,
        vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            invocation_started_for(before, unpinned_wallet_pin()),
            invocation_started_for(after, unpinned_wallet_pin()),
            invocation_started_for(never, unpinned_wallet_pin()),
            invocation_started_for(terminal_only, unpinned_wallet_pin()),
            invocation_started_for(reverted, unpinned_wallet_pin()),
        ],
    )
    .await;
    let live = test_replay_state(owner.clone(), oplog.clone(), DeletedRegions::new(), None)
        .await
        .unwrap();
    for entry in [
        // The request of an entity body is not a request of its invocation.
        OplogEntry::invocation_cancel_requested(never, Some(OplogIndex::from_u64(4))),
        request(before),
        invocation_settled_for(before),
        invocation_settled_for(after),
        request(after),
        invocation_settled_for(never),
        invocation_finished_for(terminal_only),
        request(terminal_only),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let reverted_request = oplog.add(request(reverted)).await.unwrap();
    oplog.add(invocation_settled_for(reverted)).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let requested = |replay: &ReplayState| {
        [before, after, never, terminal_only, reverted]
            .map(|id| replay.cancel_requested_before_settlement(id))
    };
    assert_eq!(requested(&live), [true, false, false, false, true]);

    let rebuilt = test_replay_state(owner.clone(), oplog.clone(), DeletedRegions::new(), None)
        .await
        .unwrap();
    assert_eq!(requested(&rebuilt), [true, false, false, false, true]);

    let after_revert = test_replay_state(
        owner,
        oplog,
        DeletedRegions::from_regions([OplogRegion {
            start: reverted_request,
            end: reverted_request,
        }]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(requested(&after_revert), [true, false, false, false, false]);
}

fn anchored_claim(anchor: u64, ordinal: u64) -> StartClaim {
    StartClaim::unowned(
        &HostFunctionName::MonotonicClockNow,
        &DurableFunctionType::ReadLocal,
    )
    .with_invocation_id(Some(DurableInvocationId::new(
        OplogIndex::from_u64(anchor),
        ordinal,
    )))
}

async fn claim_anchored(rs: &ReplayState, anchor: u64, ordinal: u64) -> ReplayCallHandle {
    let ReplayStartClaimOutcome::Claimed { handle, .. } = rs
        .claim_start_or_replay_end(anchored_claim(anchor, ordinal))
        .await
        .unwrap()
    else {
        panic!("the Start of guest call {ordinal} of anchor {anchor} must be claimed");
    };
    handle
}

/// Consumes the next `AgentInvocationStarted` and opens its invocation anchor.
async fn start_open_invocation(rs: &ReplayState) -> OplogIndex {
    start_open_invocation_with_handle(rs).await.0
}

/// [`start_open_invocation`], also returning the anchor's [`ExportReturned`] handle.
async fn start_open_invocation_with_handle(rs: &ReplayState) -> (OplogIndex, ExportReturned) {
    let started = rs
        .get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("an invocation starts");
    let export_returned = ExportReturned::default();
    rs.open_invocation_anchor(started.oplog_index, export_returned.clone())
        .await
        .unwrap();
    (started.oplog_index, export_returned)
}

async fn read_open_anchor_terminal(
    rs: &ReplayState,
    invocation_id: golem_common::model::InvocationId,
) -> Result<Option<(OplogIndex, OplogEntry)>, WorkerExecutorError> {
    tokio::time::timeout(
        Duration::from_secs(2),
        rs.get_oplog_entry_agent_invocation_terminal_in_open_anchor(
            &invocation_id,
            TerminalRead::AtReturn,
            || (),
        ),
    )
    .await
    .expect("the open-anchor terminal read must not hang")
}

#[test]
#[test_r::timeout("30s")]
async fn open_anchor_keeps_retained_starts_claimable_after_the_invocation_terminal() {
    // A background Start recorded before Finished is still unclaimed when the primary Store reads
    // Finished; its End and another background call follow Finished, then the settlement.
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        anchored_start(2, 0),
        invocation_finished(),
        end_for(3, 41),
        anchored_start(2, 1),
        end_for(6, 42),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    assert_eq!(anchor, OplogIndex::from_u64(2));

    let (index, entry) = read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .expect("the invocation terminal is recorded");
    assert_eq!(index, OplogIndex::from_u64(4));
    assert!(matches!(entry, OplogEntry::AgentInvocationFinished { .. }));
    assert!(
        rs.has_unclaimed_retained_starts(),
        "the background Start recorded before Finished stays retained for its claim"
    );

    let first = claim_anchored(&rs, 2, 0).await;
    assert_eq!(first.start_idx(), OplogIndex::from_u64(3));
    assert!(matches!(
        rs.await_resolution(first).await.unwrap(),
        Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(5)
    ));
    let second = claim_anchored(&rs, 2, 1).await;
    assert_eq!(second.start_idx(), OplogIndex::from_u64(6));
    rs.await_resolution(second).await.unwrap();
    assert!(!rs.has_unclaimed_retained_starts());
    assert_eq!(
        rs.last_replayed_index(),
        OplogIndex::from_u64(8),
        "the settlement is skipped as a hint before the anchor is closed"
    );

    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(8))
    );
}

#[test]
#[test_r::timeout("30s")]
async fn replay_does_not_end_while_a_terminal_read_is_in_progress() {
    // A terminal read consumes the terminal and the hints after it before its invocation
    // receives the terminal. Until the read returns, the replay of the busy period must not end:
    // the invocation would continue live with a terminal that replay already consumed, and
    // record its settlement a second time.
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    start_open_invocation(&rs).await;
    let reading = rs.begin_terminal_read();
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .expect("the invocation terminal is recorded");
    assert!(rs.at_replay_tail());

    let mut head = Box::pin(rs.wait_for_agent_invocation_started_at_head(|| ()));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), head.as_mut())
            .await
            .is_err(),
        "the replay ended while a terminal read was in progress"
    );
    drop(reading);
    let started_at_head = tokio::time::timeout(Duration::from_secs(2), head)
        .await
        .expect("the replay ends once the terminal read returned")
        .unwrap();
    assert!(!started_at_head);
}

#[test]
#[test_r::timeout("30s")]
async fn ordinary_reader_waits_for_the_open_anchor_terminal_once_the_export_returned() {
    // After the export returned, background work replaying past an agent entry cannot consume
    // the terminal of its own open invocation: its positional read waits until the primary
    // Store read the terminal.
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        remove_retry_policy(),
        invocation_finished(),
        remove_retry_policy(),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    let invocation_id = replayed_invocation_id();
    let mut terminal = Box::pin(rs.get_oplog_entry_agent_invocation_terminal_in_open_anchor(
        &invocation_id,
        TerminalRead::AtReturn,
        || (),
    ));
    assert_pending(&mut terminal, "the terminal read behind an agent entry").await;

    let (index, _) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(index, OplogIndex::from_u64(3));
    let mut background = Box::pin(rs.get_oplog_entry(None));
    assert_pending(
        &mut background,
        "a positional read behind the open terminal",
    )
    .await;

    let (index, _) = terminal.await.unwrap().unwrap();
    assert_eq!(index, OplogIndex::from_u64(4));
    let (index, entry) = background.await.unwrap();
    assert_eq!(index, OplogIndex::from_u64(5));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(6))
    );
}

#[test]
#[test_r::timeout("30s")]
async fn ordinary_reader_reaching_the_open_terminal_before_the_export_returned_does_not_wait() {
    // Before the export returned, a positional read that reaches the terminal is the guest's
    // own divergent read: it receives the terminal, which its caller rejects, instead of
    // waiting for a terminal read the blocked primary Store never makes.
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    start_open_invocation(&rs).await;
    let (index, entry) = tokio::time::timeout(Duration::from_secs(2), rs.get_oplog_entry(None))
        .await
        .expect("a positional read before the export returned must not hang")
        .unwrap();
    assert_eq!(index, OplogIndex::from_u64(3));
    assert!(matches!(entry, OplogEntry::AgentInvocationFinished { .. }));
}

#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_tolerates_a_never_claimed_closed_start_before_the_settlement() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        anchored_start(2, 0),
        end_for(4, 42),
        invocation_settled_for(replayed_invocation_id()),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(6))
    );
    assert!(
        !rs.has_unclaimed_retained_starts(),
        "the abandoned Start is dropped at the settlement"
    );
    let next = rs
        .get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("the next invocation starts");
    assert_eq!(next.oplog_index, OplogIndex::from_u64(7));
}

#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_rejects_history_that_ended_background_work_cannot_consume() {
    // A never-claimed Start without a terminal before the settlement, and the next invocation
    // started without a settlement, are divergences rather than the replay tail.
    for entries in [
        vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            invocation_finished(),
            anchored_start(2, 0),
            invocation_settled_for(replayed_invocation_id()),
            end_for(4, 42),
        ],
        vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            invocation_finished(),
            invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        ],
        vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            invocation_finished(),
            remove_retry_policy(),
            invocation_settled_for(other_invocation_id()),
            invocation_settled_for(replayed_invocation_id()),
        ],
    ] {
        let rs = replay_state_over(entries).await;
        let anchor = start_open_invocation(&rs).await;
        read_open_anchor_terminal(&rs, replayed_invocation_id())
            .await
            .unwrap()
            .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            rs.close_invocation_anchor(anchor, &replayed_invocation_id()),
        )
        .await
        .expect("closing an anchor must not hang");
        assert!(
            matches!(
                result,
                Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
            ),
            "expected a divergence, got {result:?}"
        );
    }
}

#[test]
#[test_r::timeout("30s")]
async fn open_anchor_terminal_read_rejects_an_invocation_boundary_before_its_terminal() {
    for (head, then) in [
        (invocation_finished_for(other_invocation_id()), None),
        (
            invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
            None,
        ),
        (
            invocation_settled_for(other_invocation_id()),
            Some(invocation_finished()),
        ),
        (
            invocation_settled_for(replayed_invocation_id()),
            Some(invocation_finished()),
        ),
    ] {
        let mut entries = vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            head,
        ];
        entries.extend(then);
        let rs = replay_state_over(entries).await;
        start_open_invocation(&rs).await;
        let result = read_open_anchor_terminal(&rs, replayed_invocation_id()).await;
        assert!(
            matches!(
                result,
                Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
            ),
            "expected a divergence, got {result:?}"
        );
    }
}

#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_at_the_replay_tail_keeps_the_retained_starts() {
    // The recorded run crashed between Finished and the settlement.
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        anchored_start(2, 0),
        invocation_finished(),
        end_for(3, 41),
        anchored_start(2, 1),
        end_for(6, 42),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let call = claim_anchored(&rs, 2, 0).await;
    rs.await_resolution(call).await.unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::ReplayTail
    );
    assert!(
        rs.has_unclaimed_retained_starts(),
        "the live invocation end releases the Start left unclaimed at the replay tail"
    );
}

#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_finds_a_settlement_skipped_with_the_terminal() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        invocation_settled_for(replayed_invocation_id()),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rs.last_replayed_index(),
        OplogIndex::from_u64(4),
        "the settlement hint is skipped together with the terminal"
    );
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(4))
    );
}

#[test]
#[test_r::timeout("30s")]
async fn interleaved_starts_of_two_anchors_are_claimed_by_their_own_invocations() {
    // A store task of invocation A resumes while B runs and records a Start with A's
    // invocation id; B's own call is recorded after it, and their terminals interleave.
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        anchored_start(2, 0),
        invocation_finished(),
        end_for(3, 41),
        invocation_settled_for(replayed_invocation_id()),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        anchored_start(2, 1),
        anchored_start(7, 0),
        end_for(9, 43),
        end_for(8, 42),
        invocation_finished_for(other_invocation_id()),
        invocation_settled_for(other_invocation_id()),
    ])
    .await;
    let anchor_a = start_open_invocation(&rs).await;
    let call = claim_anchored(&rs, 2, 0).await;
    assert_eq!(call.start_idx(), OplogIndex::from_u64(3));
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    rs.await_resolution(call).await.unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor_a, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(6))
    );

    let anchor_b = start_open_invocation(&rs).await;
    assert_eq!(anchor_b, OplogIndex::from_u64(7));
    let call_b = claim_anchored(&rs, 7, 0).await;
    assert_eq!(call_b.start_idx(), OplogIndex::from_u64(9));
    let call_a = claim_anchored(&rs, 2, 1).await;
    assert_eq!(call_a.start_idx(), OplogIndex::from_u64(8));
    assert!(matches!(
        rs.await_resolution(call_b).await.unwrap(),
        Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(10)
    ));
    assert!(matches!(
        rs.await_resolution(call_a).await.unwrap(),
        Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(11)
    ));
    let (index, _) = read_open_anchor_terminal(&rs, other_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(index, OplogIndex::from_u64(12));
    assert_eq!(
        rs.close_invocation_anchor(anchor_b, &other_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(13))
    );
}

/// Entries of A (anchored at 2), which left background work and settled, and of B (anchored at
/// 5), which recorded its result. `resumed`, from 7 on, is what A's work recorded when it resumed
/// before B settled.
fn resumed_work_before_the_settlement(resumed: Vec<OplogEntry>) -> Vec<OplogEntry> {
    let mut entries = vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        invocation_settled_for(replayed_invocation_id()),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        invocation_finished_for(other_invocation_id()),
    ];
    entries.extend(resumed);
    entries.push(invocation_settled_for(other_invocation_id()));
    entries
}

/// Closes A and reads B's terminal over [`resumed_work_before_the_settlement`]. Returns the
/// anchors of A and B.
async fn replay_until_only_resumed_work_is_left(rs: &ReplayState) -> (OplogIndex, OplogIndex) {
    let anchor_a = start_open_invocation(rs).await;
    read_open_anchor_terminal(rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor_a, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(4))
    );
    let anchor_b = start_open_invocation(rs).await;
    read_open_anchor_terminal(rs, other_invocation_id())
        .await
        .unwrap()
        .unwrap();
    (anchor_a, anchor_b)
}

/// The guest consumes the delivery at `marker` of the claimed call at `start`.
async fn consume_delivery(rs: &ReplayState, start: u64, marker: u64) {
    rs.await_completion_delivery(
        OplogIndex::from_u64(start),
        OplogIndex::from_u64(marker),
        None,
    )
    .await
    .unwrap()
    .acknowledge();
}

/// The resumed work of a closed invocation records a call that the guest received before B
/// settled. B's close waits for that work to consume the delivery marker, on both kinds of agent,
/// and whether or not the work claimed the call before the close looks.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_waits_for_a_delivery_to_resumed_work_of_a_closed_invocation() {
    for (overlap, claimed_first) in [
        (InvocationOverlap::Overlapping, false),
        (InvocationOverlap::Overlapping, true),
        (InvocationOverlap::Serial, false),
        (InvocationOverlap::Serial, true),
    ] {
        let rs = replay_state_with_overlap_over(
            resumed_work_before_the_settlement(vec![
                anchored_start(2, 0),
                end_for(7, 41),
                delivered_for(7),
            ]),
            ReplayOverlap::new(overlap, BTreeMap::new()),
        )
        .await;
        let (_, anchor_b) = replay_until_only_resumed_work_is_left(&rs).await;
        let claimed = match claimed_first {
            true => Some(claim_anchored(&rs, 2, 0).await),
            false => None,
        };

        let invocation_b = other_invocation_id();
        let mut close_b = Box::pin(rs.close_invocation_anchor(anchor_b, &invocation_b));
        assert_pending(&mut close_b, "B's close at the delivery marker of A's work").await;

        let call = match claimed {
            Some(call) => call,
            None => claim_anchored(&rs, 2, 0).await,
        };
        assert_eq!(call.start_idx(), OplogIndex::from_u64(7));
        rs.await_resolution(call).await.unwrap();
        consume_delivery(&rs, 7, 9).await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), close_b)
                .await
                .expect("B's close is decided once A's work consumed its marker")
                .unwrap(),
            SettledAt::Recorded(OplogIndex::from_u64(10)),
            "{overlap:?}, claimed first: {claimed_first}"
        );
    }
}

/// The entries of A (anchored at 2), which runs, and of B (anchored at 3), which settles after
/// the guest received the result of A's call.
fn delivery_to_an_overlapping_invocation() -> Vec<OplogEntry> {
    vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        invocation_finished_for(other_invocation_id()),
        anchored_start(2, 0),
        end_for(5, 41),
        delivered_for(5),
        invocation_settled_for(other_invocation_id()),
    ]
}

/// A runs while B settles: the close of B waits for A to claim its call and to consume the
/// delivery marker.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_waits_for_a_delivery_to_an_overlapping_invocation() {
    let rs = overlapping_replay_state_over(delivery_to_an_overlapping_invocation()).await;
    start_open_invocation(&rs).await;
    let anchor_b = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, other_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let invocation_b = other_invocation_id();
    let mut close_b = Box::pin(rs.close_invocation_anchor(anchor_b, &invocation_b));
    assert_pending(&mut close_b, "B's close at the delivery marker of A").await;

    let call = claim_anchored(&rs, 2, 0).await;
    rs.await_resolution(call).await.unwrap();
    consume_delivery(&rs, 5, 7).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), close_b)
            .await
            .expect("B's close is decided once A consumed its marker")
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(8))
    );
}

/// The resumed work of a closed invocation records a retry-policy change, which its positional
/// read consumes.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_waits_for_a_positional_read_of_resumed_work_of_a_closed_invocation() {
    let rs = overlapping_replay_state_over(resumed_work_before_the_settlement(vec![
        invocation_remove_retry_policy(2, 0),
    ]))
    .await;
    let (anchor_a, anchor_b) = replay_until_only_resumed_work_is_left(&rs).await;
    let invocation_b = other_invocation_id();
    let mut close_b = Box::pin(rs.close_invocation_anchor(anchor_b, &invocation_b));
    assert_pending(
        &mut close_b,
        "B's close at the retry-policy change of A's work",
    )
    .await;

    positional_read_of(&rs, anchor_a).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), close_b)
            .await
            .expect("B's close is decided once A's work read its entry")
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(8))
    );
}

/// No work claims the recorded call, so the agent becomes idle while the walk waits for it: the
/// delivery marker is a divergence then.
#[test]
#[test_r::timeout("30s")]
async fn an_idle_agent_ends_the_wait_of_a_settlement_walk_for_other_work() {
    let rs = overlapping_replay_state_over(resumed_work_before_the_settlement(vec![
        anchored_start(2, 0),
        end_for(7, 41),
        delivered_for(7),
    ]))
    .await;
    let (_, anchor_b) = replay_until_only_resumed_work_is_left(&rs).await;
    let invocation_b = other_invocation_id();
    let park = WalkPark::default();
    assert_eq!(park.index(), None);
    let mut walk = Box::pin(rs.walk_to_settlement(anchor_b, &invocation_b, &park));
    assert_pending(&mut walk, "the walk at the delivery marker of other work").await;
    assert_eq!(park.index(), Some(OplogIndex::from_u64(9)));

    let error = rs
        .close_anchor_at_idle(anchor_b, &invocation_b, &park)
        .await
        .expect_err("nothing can consume the marker of an idle agent");
    assert!(
        matches!(error, WorkerExecutorError::UnexpectedOplogEntry { .. })
            && error.to_string().contains("CompletionDelivered"),
        "unexpected error: {error}"
    );
}

/// A runs but never claims its recorded call, so its delivery marker is a divergence once the
/// agent is idle.
#[test]
#[test_r::timeout("30s")]
async fn an_idle_agent_ends_the_wait_of_a_settlement_walk_for_an_overlapping_invocation() {
    let rs = overlapping_replay_state_over(delivery_to_an_overlapping_invocation()).await;
    start_open_invocation(&rs).await;
    let anchor_b = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, other_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let invocation_b = other_invocation_id();
    let park = WalkPark::default();
    let mut walk = Box::pin(rs.walk_to_settlement(anchor_b, &invocation_b, &park));
    assert_pending(&mut walk, "the walk at the delivery marker of A").await;
    assert_eq!(park.index(), Some(OplogIndex::from_u64(7)));

    let error = rs
        .close_anchor_at_idle(anchor_b, &invocation_b, &park)
        .await
        .expect_err("A cannot consume the marker of an idle agent");
    assert!(
        matches!(error, WorkerExecutorError::UnexpectedOplogEntry { .. })
            && error.to_string().contains("CompletionDelivered"),
        "unexpected error: {error}"
    );
}

/// The idle decision applies only to the entry the walk waited at: the work moved the cursor to
/// its next entry since, so the walk goes on.
#[test]
#[test_r::timeout("30s")]
async fn an_idle_decision_does_not_reject_a_later_entry_of_other_work() {
    let rs = overlapping_replay_state_over(resumed_work_before_the_settlement(vec![
        anchored_start(2, 0),
        end_for(7, 41),
        delivered_for(7),
        anchored_start(2, 1),
        end_for(10, 42),
        delivered_for(10),
    ]))
    .await;
    let (_, anchor_b) = replay_until_only_resumed_work_is_left(&rs).await;
    let invocation_b = other_invocation_id();
    let park = WalkPark::default();
    let mut walk = Box::pin(rs.walk_to_settlement(anchor_b, &invocation_b, &park));
    assert_pending(
        &mut walk,
        "the walk at the first delivery marker of other work",
    )
    .await;
    assert_eq!(park.index(), Some(OplogIndex::from_u64(9)));

    let call = claim_anchored(&rs, 2, 0).await;
    rs.await_resolution(call).await.unwrap();
    consume_delivery(&rs, 7, 9).await;
    assert_eq!(
        rs.close_anchor_at_idle(anchor_b, &invocation_b, &park)
            .await
            .expect("the marker at 12 is not the one the walk waited at"),
        None
    );

    let call = claim_anchored(&rs, 2, 1).await;
    rs.await_resolution(call).await.unwrap();
    consume_delivery(&rs, 10, 12).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), walk)
            .await
            .expect("the walk goes on after the idle decision")
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(13))
    );
}

/// The start of the next invocation at the head waits for the replay driver, not for other work,
/// so the agent's idle does not decide the walk.
#[test]
#[test_r::timeout("30s")]
async fn a_settlement_walk_at_the_start_of_an_invocation_does_not_wait_for_other_work() {
    let rs = overlapping_replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    let invocation = replayed_invocation_id();
    read_open_anchor_terminal(&rs, invocation)
        .await
        .unwrap()
        .unwrap();
    let park = WalkPark::default();
    let mut walk = Box::pin(rs.walk_to_settlement(anchor, &invocation, &park));
    assert_pending(&mut walk, "the walk at the start of another invocation").await;
    assert_eq!(park.index(), None);
    assert_eq!(
        rs.close_anchor_at_idle(anchor, &invocation, &park)
            .await
            .unwrap(),
        None
    );
}

/// The entries of two invocations that overlap: B (anchored at 3) starts while A (anchored at
/// 2) runs, and B ends and settles before A's terminal.
fn overlapping_invocations_ending_out_of_order() -> Vec<OplogEntry> {
    vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        invocation_finished_for(other_invocation_id()),
        invocation_settled_for(other_invocation_id()),
        invocation_finished(),
        invocation_settled_for(replayed_invocation_id()),
    ]
}

#[test]
#[test_r::timeout("30s")]
async fn overlapping_invocations_read_their_own_terminals_and_settlements() {
    let rs = overlapping_replay_state_over(overlapping_invocations_ending_out_of_order()).await;
    let anchor_a = start_open_invocation(&rs).await;
    let anchor_b = start_open_invocation(&rs).await;
    assert_eq!(
        (anchor_a, anchor_b),
        (OplogIndex::from_u64(2), OplogIndex::from_u64(3))
    );

    let invocation_a = replayed_invocation_id();
    let mut terminal_a = Box::pin(rs.get_oplog_entry_agent_invocation_terminal_in_open_anchor(
        &invocation_a,
        TerminalRead::AtReturn,
        || (),
    ));
    assert_pending(&mut terminal_a, "A's terminal read at B's terminal").await;
    let (index, _) = read_open_anchor_terminal(&rs, other_invocation_id())
        .await
        .unwrap()
        .expect("B's terminal is recorded");
    assert_eq!(index, OplogIndex::from_u64(4));

    // A's terminal read passes B's settlement, which only B's close consumes.
    let (index, entry) = tokio::time::timeout(Duration::from_secs(2), terminal_a)
        .await
        .expect("A's terminal read must not hang")
        .unwrap()
        .expect("A's terminal is recorded");
    assert_eq!(index, OplogIndex::from_u64(6));
    assert!(matches!(entry, OplogEntry::AgentInvocationFinished { .. }));
    assert_eq!(
        rs.close_invocation_anchor(anchor_b, &other_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(5))
    );
    assert_eq!(
        rs.close_invocation_anchor(anchor_a, &invocation_a)
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(7))
    );
}

#[test]
#[test_r::timeout("30s")]
async fn a_runtime_card_audit_survives_the_close_of_an_overlapping_invocation() {
    use crate::worker::owner_wallet::{OwnerWallet, WalletBaseline};
    use crate::worker::tasks::{RuntimeAppendTasks, WorkerTasks};
    use golem_common::model::agent::ResolvedOwnerContext;

    let metadata = wallet_test_component(ComponentId::new(), EnvironmentId::new());
    let owner_id = OwnedAgentId::new(metadata.environment_id, &AgentId::random_reserved());
    let wallet_pin = InvocationWalletPin {
        wallet_token: WalletVersionToken {
            wallet_id_hash: CardHolder::Agent(AgentCardHolder {
                environment_id: owner_id.environment_id,
                agent_id: owner_id.agent_id,
            })
            .wallet_id_hash(),
            generation: 0,
        },
        pinned_card_ids: Vec::new(),
        scope_card_id: None,
    };
    let card = stored_test_card(CardId::new());
    // A starts at 2 and B at 3. The parent-less audit at 4 belongs to A's runtime-card
    // creation, B ends and settles before A consumes it, then A ends and settles.
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        OplogEntry::recovery_succeeded(),
        invocation_started(wallet_pin.clone()),
        invocation_started_for(other_invocation_id(), wallet_pin),
        OplogEntry::CardDerived {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            card: Box::new(card.clone()),
            wallet_generation: 0,
            transfer_id: None,
        },
        invocation_finished_for(other_invocation_id()),
        invocation_settled_for(other_invocation_id()),
        invocation_finished(),
        invocation_settled_for(replayed_invocation_id()),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let baseline = WalletBaseline::new(
        owner_id.clone(),
        ResolvedOwnerContext::OplogProcessor,
        Arc::new(WalletComponentService {
            metadata: metadata.clone(),
            revisions: Default::default(),
        }),
        &metadata,
        &golem_common::model::AgentStatusRecord::default(),
        None,
        Vec::new(),
    )
    .unwrap();
    let interest_index = Arc::new(crate::services::card_interest::CardInterestIndex::new());
    let wallet = OwnerWallet::new(
        baseline,
        Arc::new(RuntimeAppendTasks::default()),
        WorkerTasks::default(),
        Arc::new(tokio::sync::Mutex::new(())),
        interest_index.clone(),
    )
    .await
    .unwrap();
    wallet.activate_interest().await;
    let rs = ReplayState::new_for_owner(
        None,
        owner_id,
        oplog.clone(),
        DeletedRegions::default(),
        None,
        crate::durable_host::tool::operation::OwnerToolOperations::new(),
        OplogIndex::from_u64(8),
        Some(wallet.clone()),
        false,
        ReplayOverlap::new(InvocationOverlap::Overlapping, BTreeMap::new()),
    )
    .await
    .unwrap();

    let anchor_a = start_open_invocation(&rs).await;
    let anchor_b = start_open_invocation(&rs).await;
    assert!(wallet.has_recorded_derivation(card.card_id()));
    read_open_anchor_terminal(&rs, other_invocation_id())
        .await
        .unwrap()
        .expect("B's terminal is recorded");
    assert_eq!(
        rs.close_invocation_anchor(anchor_b, &other_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(6))
    );
    assert!(
        wallet.has_recorded_derivation(card.card_id()),
        "the close of B removed the unconsumed audit of A"
    );
    assert!(
        wallet
            .recorded_derivation(OplogIndex::from_u64(3), None, &card)
            .await
            .unwrap()
    );

    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .expect("A's terminal is recorded");
    assert!(
        wallet
            .recorded_derivation(OplogIndex::from_u64(3), None, &card)
            .await
            .is_err(),
        "a consumed audit refuses a second consumption until the next close"
    );
    assert_eq!(
        rs.close_invocation_anchor(anchor_a, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(8))
    );
    assert!(!wallet.has_recorded_derivation(card.card_id()));
    drop(interest_index);
}

#[test]
#[test_r::timeout("30s")]
async fn a_settlement_walk_drains_retained_calls_after_another_invocation_settles() {
    for prefetched in [false, true] {
        let rs = overlapping_replay_state_over(vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            anchored_start(2, 0),
            invocation_finished(),
            invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
            invocation_finished_for(other_invocation_id()),
            invocation_settled_for(other_invocation_id()),
            end_for(3, 41),
            discarded_for(3),
            invocation_settled_for(replayed_invocation_id()),
        ])
        .await;
        let anchor_a = start_open_invocation(&rs).await;
        if prefetched {
            let call = claim_anchored(&rs, 2, 0).await;
            assert!(matches!(
                rs.await_resolution(call).await.unwrap(),
                Resolution::CompletedButDiscarded { end_idx, marker_idx, .. }
                    if end_idx == OplogIndex::from_u64(8)
                        && marker_idx == OplogIndex::from_u64(9)
            ));
            assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(3));
        }
        read_open_anchor_terminal(&rs, replayed_invocation_id())
            .await
            .unwrap()
            .unwrap();
        let anchor_b = start_open_invocation(&rs).await;
        read_open_anchor_terminal(&rs, other_invocation_id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            rs.close_invocation_anchor(anchor_b, &other_invocation_id())
                .await
                .unwrap(),
            SettledAt::Recorded(OplogIndex::from_u64(7))
        );
        assert_eq!(
            rs.close_invocation_anchor(anchor_a, &replayed_invocation_id())
                .await
                .unwrap(),
            SettledAt::Recorded(OplogIndex::from_u64(10))
        );
        assert!(!rs.has_unclaimed_retained_starts());
    }
}

#[test]
#[test_r::timeout("30s")]
async fn a_serial_settlement_walk_rejects_a_passed_foreign_settlement() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        invocation_settled_for(other_invocation_id()),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id()).await,
        Err(WorkerExecutorError::UnexpectedOplogEntry { divergence })
            if divergence.oplog_index == OplogIndex::from_u64(4)
    ));
}

#[test]
#[test_r::timeout("30s")]
async fn a_serial_agent_reading_another_invocations_terminal_is_a_divergence() {
    // The same history replayed for a serial agent: the second invocation cannot have started
    // while the first ran.
    let rs = replay_state_over(overlapping_invocations_ending_out_of_order()).await;
    start_open_invocation(&rs).await;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        rs.get_oplog_entry_agent_invocation_terminal_in_open_anchor(
            &replayed_invocation_id(),
            TerminalRead::AtReturn,
            || (),
        ),
    )
    .await
    .expect("the terminal read of a serial agent must not wait for another invocation");
    assert!(
        result.is_err(),
        "a serial agent's terminal read must reject another invocation's start, got {result:?}"
    );
}

/// `overlapping_invocations_ending_out_of_order`, after an update to revision 2.
fn overlapping_invocations_after_an_update() -> Vec<OplogEntry> {
    let mut entries = overlapping_invocations_ending_out_of_order();
    entries.insert(
        1,
        OplogEntry::SuccessfulUpdate {
            timestamp: Timestamp::now_utc(),
            target_revision: ComponentRevision::new(2).unwrap(),
            new_component_size: 100,
            new_total_linear_memory_size: None,
            new_active_plugins: Default::default(),
            snapshot_assisted_details: None,
            bootstrap: None,
        },
    );
    entries
}

/// The overlap of an agent whose revision 1 has `before` and whose revision 2 has `after`.
fn overlap_changing_in_an_update(
    before: InvocationOverlap,
    after: InvocationOverlap,
) -> ReplayOverlap {
    ReplayOverlap::new(before, [(ComponentRevision::new(2).unwrap(), after)].into())
}

#[test]
#[test_r::timeout("30s")]
async fn invocations_overlap_after_an_update_that_makes_the_agent_type_not_serial() {
    // Replay starts serial, and the history after the update was recorded with overlapping
    // invocations: it replays in overlap mode.
    let rs = replay_state_with_overlap_over(
        overlapping_invocations_after_an_update(),
        overlap_changing_in_an_update(InvocationOverlap::Serial, InvocationOverlap::Overlapping),
    )
    .await;
    let anchor_a = start_open_invocation(&rs).await;
    let anchor_b = start_open_invocation(&rs).await;
    let invocation_a = replayed_invocation_id();
    let mut terminal_a = Box::pin(rs.get_oplog_entry_agent_invocation_terminal_in_open_anchor(
        &invocation_a,
        TerminalRead::AtReturn,
        || (),
    ));
    assert_pending(&mut terminal_a, "A's terminal read at B's terminal").await;
    let (index, _) = read_open_anchor_terminal(&rs, other_invocation_id())
        .await
        .unwrap()
        .expect("B's terminal is recorded");
    assert_eq!(index, OplogIndex::from_u64(5));
    let (index, _) = tokio::time::timeout(Duration::from_secs(2), terminal_a)
        .await
        .expect("A's terminal read must not hang")
        .unwrap()
        .expect("A's terminal is recorded");
    assert_eq!(index, OplogIndex::from_u64(7));
    assert_eq!(
        rs.close_invocation_anchor(anchor_b, &other_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(6))
    );
    assert_eq!(
        rs.close_invocation_anchor(anchor_a, &invocation_a)
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(8))
    );
}

#[test]
#[test_r::timeout("30s")]
async fn invocations_after_an_update_that_makes_the_agent_type_serial_must_not_overlap() {
    // Replay starts in overlap mode, but the update made the agent type serial: overlapping
    // invocations after it are a divergence.
    let rs = replay_state_with_overlap_over(
        overlapping_invocations_after_an_update(),
        overlap_changing_in_an_update(InvocationOverlap::Overlapping, InvocationOverlap::Serial),
    )
    .await;
    start_open_invocation(&rs).await;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        rs.get_oplog_entry_agent_invocation_terminal_in_open_anchor(
            &replayed_invocation_id(),
            TerminalRead::AtReturn,
            || (),
        ),
    )
    .await
    .expect("the terminal read after the update must not wait for another invocation");
    assert!(
        result.is_err(),
        "the terminal read after the update must reject another invocation's start, got {result:?}"
    );
}

#[test]
#[test_r::timeout("30s")]
async fn a_guest_stream_read_of_another_overlapping_invocation_holds_the_settlement_walk() {
    // B's guest read is recorded between A's terminal and A's settlement; it names B, so A's
    // close waits for B to consume it instead of closing over it.
    let mut read = consumer_observation(0, true, false);
    set_observation_invocation(&mut read, 3);
    let rs = overlapping_replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        invocation_finished(),
        read,
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor_a = start_open_invocation(&rs).await;
    start_open_invocation(&rs).await;
    let invocation_a = replayed_invocation_id();
    let (index, _) = read_open_anchor_terminal(&rs, invocation_a)
        .await
        .unwrap()
        .expect("A's terminal is recorded");
    assert_eq!(index, OplogIndex::from_u64(4));
    let mut close_a = Box::pin(rs.close_invocation_anchor(anchor_a, &invocation_a));
    assert_pending(&mut close_a, "A's close at B's guest read").await;
}

/// Records the invocation anchored at `anchor` as the reader of a guest consumer observation.
fn set_observation_invocation(entry: &mut OplogEntry, anchor: u64) {
    use golem_common::model::durable_stream::{StreamConsumerObservation, StreamSessionRecord};
    let OplogEntry::StreamSession {
        record: OplogPayload::Inline(record),
        ..
    } = entry
    else {
        unreachable!();
    };
    let (StreamSessionRecord::ConsumerItemValue(
        golem_common::model::durable_stream::StreamConsumerItemValueRecord { observation, .. },
    )
    | StreamSessionRecord::ConsumerTerminal(
        golem_common::model::durable_stream::StreamConsumerTerminalRecord { observation, .. },
    )) = record.as_mut()
    else {
        unreachable!();
    };
    let StreamConsumerObservation::Guest { invocation, .. } = observation else {
        unreachable!();
    };
    *invocation = Some(OplogIndex::from_u64(anchor));
}

/// A `RemoveRetryPolicy` that the guest call `ordinal` of the invocation anchored at `anchor`
/// records in the primary Store.
fn invocation_remove_retry_policy(anchor: u64, ordinal: u64) -> OplogEntry {
    OplogEntry::RemoveRetryPolicy {
        timestamp: Timestamp::now_utc(),
        entity_parent_start_index: None,
        invocation_id: Some(DurableInvocationId::new(
            OplogIndex::from_u64(anchor),
            ordinal,
        )),
        name: "replay-policy".to_string(),
    }
}

async fn positional_read_of(
    rs: &ReplayState,
    anchor: OplogIndex,
) -> Result<crate::durable_host::PositionalRead, WorkerExecutorError> {
    rs.get_oplog_entry_or_replay_end_with_admission(None, Some(anchor), None)
        .await
}

#[test]
#[test_r::timeout("30s")]
async fn a_retry_policy_change_of_another_overlapping_invocation_waits_for_it() {
    // B's change is recorded before A's: A's read waits at it until B consumes it.
    let rs = overlapping_replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        invocation_remove_retry_policy(3, 0),
        invocation_remove_retry_policy(2, 0),
    ])
    .await;
    let anchor_a = start_open_invocation(&rs).await;
    let anchor_b = start_open_invocation(&rs).await;

    let mut read_a = Box::pin(positional_read_of(&rs, anchor_a));
    assert_pending(&mut read_a, "A's read at B's retry-policy change").await;
    let crate::durable_host::PositionalRead::Entry(index, _) =
        positional_read_of(&rs, anchor_b).await.unwrap()
    else {
        panic!("B reads its own change");
    };
    assert_eq!(index, OplogIndex::from_u64(4));
    let crate::durable_host::PositionalRead::Entry(index, _) =
        tokio::time::timeout(Duration::from_secs(2), read_a)
            .await
            .expect("A's read must not hang once B consumed its change")
            .unwrap()
    else {
        panic!("A reads its own change");
    };
    assert_eq!(index, OplogIndex::from_u64(5));
}

#[test]
#[test_r::timeout("30s")]
async fn a_retry_policy_change_of_an_exited_invocation_is_a_divergence() {
    // B settled before its change: no open invocation can consume it, so A's read rejects it.
    let rs = overlapping_replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        invocation_finished_for(other_invocation_id()),
        invocation_settled_for(other_invocation_id()),
        invocation_remove_retry_policy(3, 0),
    ])
    .await;
    let anchor_a = start_open_invocation(&rs).await;
    let anchor_b = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, other_invocation_id())
        .await
        .unwrap()
        .expect("B's terminal is recorded");
    assert_eq!(
        rs.close_invocation_anchor(anchor_b, &other_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(5))
    );
    let result = tokio::time::timeout(Duration::from_secs(2), positional_read_of(&rs, anchor_a))
        .await
        .expect("A's read must not wait for an invocation that exited");
    assert!(
        matches!(
            result,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ),
        "A's read must reject B's change, got {result:?}"
    );
}

#[test]
#[test_r::timeout("30s")]
async fn a_serial_agent_rejects_a_retry_policy_change_of_another_invocation() {
    // A change recorded by a later guest call of another invocation, read by a serial agent's
    // invocation: the readers never wait for it.
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_remove_retry_policy(9, 0),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    let result = tokio::time::timeout(Duration::from_secs(2), positional_read_of(&rs, anchor))
        .await
        .expect("a serial agent's read must not wait");
    assert!(
        matches!(
            result,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ),
        "the read must reject another invocation's change, got {result:?}"
    );
}

/// [`assert_pending`] for a future whose output is not `Debug`.
async fn assert_parked<F: Future>(future: &mut std::pin::Pin<Box<F>>, what: &str) {
    assert!(
        tokio::time::timeout(Duration::from_millis(50), future.as_mut())
            .await
            .is_err(),
        "{what} must stay parked"
    );
}

#[test]
#[test_r::timeout("30s")]
async fn delivery_marker_in_the_next_invocation_parks_until_that_invocation_starts() {
    use crate::durable_host::tail_work::TailWorkTracker;

    // Invocation A records the End at 4 and finishes at 5; its background work records 6 before
    // A settles at 7. Invocation B starts at 8, consumes the result and records the marker at 9.
    // The cursor passes A's Finished and the settlement hint while A drains, so only B's
    // AgentInvocationStarted keeps the wait passive until the drain ended.
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        owned_start_now(2),
        end_for(3, 42),
        invocation_finished(),
        remove_retry_policy(),
        invocation_settled_for(replayed_invocation_id()),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        delivered_for(3),
        invocation_finished_for(other_invocation_id()),
        invocation_settled_for(other_invocation_id()),
    ])
    .await;
    let anchor_a = start_open_invocation(&rs).await;
    let handle = rs
        .claim_owned_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
            OplogIndex::from_u64(2),
        )
        .await
        .unwrap();
    rs.await_resolution(handle).await.unwrap();
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(5));

    let tracker = TailWorkTracker::new();
    let activity = tracker.activity();
    let mut delivery = Box::pin(rs.await_completion_delivery(
        OplogIndex::from_u64(3),
        OplogIndex::from_u64(9),
        Some(&activity),
    ));
    assert_parked(&mut delivery, "a delivery wait while A drains").await;
    assert_eq!(tracker.active_count(), 0);

    let (_, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
    assert_eq!(
        rs.last_replayed_index(),
        OplogIndex::from_u64(7),
        "the settlement hint is skipped during the drain"
    );
    assert_parked(&mut delivery, "a delivery wait after the settlement hint").await;
    assert_eq!(
        tracker.active_count(),
        0,
        "a marker in the next invocation must not keep the draining invocation active"
    );
    assert_eq!(
        rs.close_invocation_anchor(anchor_a, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(7))
    );
    assert_parked(&mut delivery, "a delivery wait before B starts").await;
    assert_eq!(tracker.active_count(), 0);

    let anchor_b = start_open_invocation(&rs).await;
    delivery.await.unwrap().acknowledge();
    assert_eq!(tracker.active_count(), 1);
    read_open_anchor_terminal(&rs, other_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor_b, &other_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(11))
    );
    drop(activity);
    assert_eq!(tracker.active_count(), 0);
}

/// The invocation's own guest code, before the export returns, asks for a host call that has
/// no recorded `Start` while the next recorded entry is the invocation's terminal. Every call
/// made before the export returned precedes the terminal, so this is a divergence with or
/// without an open anchor, not a wait for the terminal read of the blocked primary Store.
#[test]
#[test_r::timeout("30s")]
async fn a_missing_start_before_the_export_returned_is_a_divergence_at_the_terminal() {
    for open in [false, true] {
        let rs = replay_state_over(vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            invocation_finished(),
            invocation_settled_for(replayed_invocation_id()),
        ])
        .await;
        if open {
            start_open_invocation(&rs).await;
        } else {
            rs.get_oplog_entry_agent_invocation_started()
                .await
                .unwrap()
                .unwrap();
        }
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            rs.claim_start_or_replay_end(anchored_claim(2, 0)),
        )
        .await;
        assert!(
            matches!(
                result,
                Ok(Err(WorkerExecutorError::UnexpectedOplogEntry { .. }))
            ),
            "open anchor = {open}: expected a divergence, got {:?}",
            result.map(|r| r.map(|_| ()))
        );
    }
}

/// Once the export returned and the primary Store is reading the terminal, a background call
/// whose `Start` is missing at the terminal waits for that read, then diverges at the next
/// entry.
#[test]
#[test_r::timeout("30s")]
async fn a_missing_background_start_waits_for_the_open_terminal_then_diverges() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        remove_retry_policy(),
        invocation_finished(),
        invocation_settled_for(replayed_invocation_id()),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
    ])
    .await;
    start_open_invocation(&rs).await;
    let invocation_id = replayed_invocation_id();
    let mut terminal = Box::pin(rs.get_oplog_entry_agent_invocation_terminal_in_open_anchor(
        &invocation_id,
        TerminalRead::AtReturn,
        || (),
    ));
    assert_pending(&mut terminal, "the terminal read behind an agent entry").await;
    let (index, _) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(index, OplogIndex::from_u64(3));

    let mut claim = Box::pin(rs.claim_start_or_replay_end(anchored_claim(2, 0)));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), claim.as_mut())
            .await
            .is_err(),
        "a missing background Start at the returned open terminal waits for the terminal read"
    );
    let (index, _) = terminal.await.unwrap().unwrap();
    assert_eq!(index, OplogIndex::from_u64(4));
    let result = tokio::time::timeout(Duration::from_secs(2), claim)
        .await
        .expect("the claim is decided once the terminal was read");
    assert!(
        matches!(
            result,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ),
        "expected a divergence at the next invocation's start, got {:?}",
        result.map(|_| ())
    );
}

/// Once the export returned, a background call whose `Start` is recorded after the terminal is
/// claimed, and its result resolves after the primary Store read the terminal.
#[test]
#[test_r::timeout("30s")]
async fn a_background_start_after_the_open_terminal_resolves_once_the_terminal_is_read() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        remove_retry_policy(),
        invocation_finished(),
        anchored_start(2, 1),
        end_for(5, 42),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    let invocation_id = replayed_invocation_id();
    let mut terminal = Box::pin(rs.get_oplog_entry_agent_invocation_terminal_in_open_anchor(
        &invocation_id,
        TerminalRead::AtReturn,
        || (),
    ));
    assert_pending(&mut terminal, "the terminal read behind an agent entry").await;
    rs.get_oplog_entry(None).await.unwrap();

    let call = tokio::time::timeout(Duration::from_secs(2), claim_anchored(&rs, 2, 1))
        .await
        .expect("a recorded background Start after the terminal is claimed");
    assert_eq!(call.start_idx(), OplogIndex::from_u64(5));
    let mut resolution = Box::pin(rs.await_resolution(call));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), resolution.as_mut())
            .await
            .is_err(),
        "the End after the open terminal resolves only once the terminal was read"
    );
    let (index, _) = terminal.await.unwrap().unwrap();
    assert_eq!(index, OplogIndex::from_u64(4));
    assert!(matches!(
        resolution.await.unwrap(),
        Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(6)
    ));
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(7))
    );
}

/// The close runs after every guest task exited, and only a guest read consumes a reserved
/// delivery marker, so a marker before the settlement is a divergence rather than a wait.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_rejects_a_reserved_delivery_marker_before_the_settlement() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        anchored_start(2, 0),
        end_for(4, 42),
        delivered_for(4),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let call = claim_anchored(&rs, 2, 0).await;
    rs.await_resolution(call).await.unwrap();
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        rs.close_invocation_anchor(anchor, &replayed_invocation_id()),
    )
    .await
    .expect("closing an anchor must not wait at a delivery marker")
    .expect_err("an unconsumed delivery marker before the settlement is a divergence");
    assert!(
        error.to_string().contains("CompletionDelivered"),
        "unexpected error: {error}"
    );
}

/// An entity body replays in its own Store and can outlive the primary Store's guest tasks, so
/// closing the anchor waits for the body to consume its entry before the settlement.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_waits_for_an_entity_body_that_can_still_consume_the_head() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        entity_remove_retry_policy(4),
        end_for(4, 42),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let (body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    let invocation_id = replayed_invocation_id();
    let mut close = Box::pin(rs.close_invocation_anchor(anchor, &invocation_id));
    assert_pending(&mut close, "closing the anchor behind an entity body entry").await;

    let (index, entry) = rs
        .get_oplog_entry(Some(OplogIndex::from_u64(4)))
        .await
        .unwrap();
    assert_eq!(index, OplogIndex::from_u64(5));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
    rs.await_resolution(body).await.unwrap();
    reconstruction.body_settled();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), close)
            .await
            .expect("the close is decided once the body consumed its entry")
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(7))
    );
}

/// An entry of an entity body nobody replays before the settlement is a divergence.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_rejects_an_entry_of_an_entity_body_nobody_replays() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        entity_remove_retry_policy(2),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        rs.close_invocation_anchor(anchor, &replayed_invocation_id()),
    )
    .await
    .expect("closing an anchor must not wait for an entity body nobody replays");
    assert!(
        matches!(
            result,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ),
        "expected a divergence, got {result:?}"
    );
}

/// The driver marks the export as returned before the primary Store reads the terminal. From
/// then on background work at the terminal waits for the terminal read instead of reporting a
/// divergence: a positional read does not take the terminal, a claim whose `Start` is missing
/// at the terminal waits, and a call whose `Start` is recorded after the terminal is claimed
/// and resolves once the terminal was read.
#[test]
#[test_r::timeout("30s")]
async fn a_marked_export_makes_background_work_wait_for_the_open_terminal_read() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        remove_retry_policy(),
        anchored_start(2, 1),
        end_for(5, 42),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let (anchor, export_returned) = start_open_invocation_with_handle(&rs).await;
    export_returned.mark();

    let mut background = Box::pin(rs.get_oplog_entry(None));
    assert_pending(
        &mut background,
        "a positional read at the marked open terminal",
    )
    .await;
    let mut missing = Box::pin(rs.claim_start_or_replay_end(anchored_claim(2, 2)));
    assert_parked(
        &mut missing,
        "a claim missing its Start at the marked open terminal",
    )
    .await;
    drop(missing);
    let call = tokio::time::timeout(Duration::from_secs(2), claim_anchored(&rs, 2, 1))
        .await
        .expect("a recorded background Start after the terminal is claimed");
    assert_eq!(call.start_idx(), OplogIndex::from_u64(5));

    let (index, _) = read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(index, OplogIndex::from_u64(3));
    let (index, _) = tokio::time::timeout(Duration::from_secs(2), background)
        .await
        .expect("the positional read continues once the terminal was read")
        .unwrap();
    assert_eq!(index, OplogIndex::from_u64(4));
    assert!(matches!(
        rs.await_resolution(call).await.unwrap(),
        Resolution::Completed { end_idx, .. } if end_idx == OplogIndex::from_u64(6)
    ));
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(7))
    );
}

fn with_parent(mut entry: OplogEntry, parent: u64) -> OplogEntry {
    let OplogEntry::Start {
        parent_start_index, ..
    } = &mut entry
    else {
        unreachable!();
    };
    *parent_start_index = Some(OplogIndex::from_u64(parent));
    entry
}

fn with_invocation_id(mut entry: OplogEntry, anchor: u64, ordinal: u64) -> OplogEntry {
    let OplogEntry::Start { invocation_id, .. } = &mut entry else {
        unreachable!();
    };
    *invocation_id = Some(DurableInvocationId::new(
        OplogIndex::from_u64(anchor),
        ordinal,
    ));
    entry
}

fn invocation_owner(anchor: u64, body: Option<u64>) -> owners::RecordOwner {
    owners::RecordOwner {
        invocation: owners::InvocationOwner::Anchor(OplogIndex::from_u64(anchor)),
        body: body.map(OplogIndex::from_u64),
    }
}

/// An owner map over: the invocation started at 2, its call at 3, its entity `Start` at 4 with a
/// body call at 5 and a nested call of that body call at 6, and its custom root at 7 with a
/// member at 8.
fn owner_map_of_one_invocation() -> owners::OwnerMap {
    let mut map = owners::OwnerMap::default();
    map.commit_invocation_started(OplogIndex::from_u64(2), replayed_invocation_id());
    for (index, entry) in [
        (3, anchored_start(2, 0)),
        (
            4,
            with_invocation_id(start_named(HostFunctionName::GolemEntityInvoke), 2, 1),
        ),
        (5, with_parent(anchored_start(4, 0), 4)),
        (6, owned_start_now(5)),
        (
            7,
            with_invocation_id(custom_start("custom", 1, None, 0), 2, 2),
        ),
        (8, observational_start_now(7, None)),
    ] {
        map.commit_start(OplogIndex::from_u64(index), &entry)
            .unwrap();
    }
    map
}

#[test]
fn record_owner_resolves_ids_parents_observers_and_agent_level_records() {
    let map = owner_map_of_one_invocation();
    let owner = |index: u64| map.owner(OplogIndex::from_u64(index)).expect("committed");
    assert_eq!(owner(3), invocation_owner(2, None));
    assert_eq!(owner(4), invocation_owner(2, None));
    assert_eq!(owner(5), invocation_owner(2, Some(4)));
    assert_eq!(owner(6), invocation_owner(2, Some(4)));
    assert_eq!(owner(7), invocation_owner(2, None));
    assert_eq!(owner(8), invocation_owner(2, None));
    assert_eq!(
        map.record_owner(
            OplogIndex::from_u64(9),
            &with_invocation_id(start_now(), 7, 1),
            false
        ),
        Ok(invocation_owner(2, None)),
        "a call numbered under a custom root takes the root's owner"
    );
    assert_eq!(
        map.record_owner(OplogIndex::from_u64(9), &start_now(), false),
        Ok(owners::RecordOwner {
            invocation: owners::InvocationOwner::AgentLevel,
            body: None,
        })
    );
}

/// A `Start` recorded while a later invocation runs keeps the owner of its invocation id and
/// its nearest body: the running invocation does not take it.
#[test]
fn record_owner_keeps_the_owner_of_the_id_while_another_invocation_runs() {
    let mut map = owner_map_of_one_invocation();
    map.commit_invocation_started(OplogIndex::from_u64(9), replayed_invocation_id());
    let resumed = with_parent(anchored_start(4, 1), 5);
    assert_eq!(
        map.record_owner(OplogIndex::from_u64(10), &resumed, false),
        Ok(invocation_owner(2, Some(4)))
    );
}

#[test]
fn record_owner_reports_orphans() {
    let mut map = owner_map_of_one_invocation();
    let orphan = |map: &owners::OwnerMap, index: u64, entry: OplogEntry, what: &str| {
        assert!(
            map.record_owner(OplogIndex::from_u64(index), &entry, false)
                .is_err(),
            "{what} is an orphan"
        );
    };
    orphan(
        &map,
        9,
        anchored_start(12, 0),
        "an id anchored at a later entry",
    );
    orphan(
        &map,
        9,
        anchored_start(1, 0),
        "an id anchored at an uncommitted entry",
    );
    orphan(
        &map,
        9,
        anchored_start(3, 0),
        "an id anchored at an ordinary Start",
    );
    orphan(&map, 9, owned_start_now(11), "a later parent");
    orphan(&map, 9, owned_start_now(1), "an uncommitted parent");
    map.truncate_after(OplogIndex::from_u64(4));
    orphan(
        &map,
        9,
        owned_start_now(5),
        "a parent beyond a shrunk replay target",
    );
    assert_eq!(
        map.record_owner(OplogIndex::from_u64(9), &owned_start_now(4), false),
        Ok(invocation_owner(2, Some(4))),
        "the entries up to the shrunk target stay"
    );
}

/// A parent or observational owner that resolves to no owner is an orphan even when the
/// invocation id resolves, unless it is pruned, a committed `Start` whose owner its invocation's
/// close dropped: a later entry, an earlier entry that was never committed, the creation entry and
/// an entry inside a closed invocation that is no `Start` are orphans. A pruned one gives way to
/// the id. The cursor tells the map which unresolved references are pruned.
#[test]
fn record_owner_refuses_a_never_committed_reference_beside_a_resolved_id() {
    let mut map = owner_map_of_one_invocation();
    let index = OplogIndex::from_u64(10);
    for (entry, what) in [
        (with_parent(anchored_start(2, 3), 11), "a later parent"),
        (
            with_invocation_id(observational_start_now(11, None), 2, 3),
            "a later observational owner",
        ),
        (
            with_parent(anchored_start(2, 3), 9),
            "an earlier parent that was never committed",
        ),
        (
            with_parent(anchored_start(2, 3), 1),
            "the creation entry as a parent",
        ),
        (
            with_invocation_id(observational_start_now(1, None), 2, 3),
            "the creation entry as an observational owner",
        ),
    ] {
        assert!(
            map.record_owner(index, &entry, false).is_err(),
            "{what} beside a resolved id is an orphan"
        );
        assert!(
            map.commit_start(index, &entry).is_err(),
            "committing {what} beside a resolved id is a divergence"
        );
        assert_eq!(map.owner(index), None, "{what} records no owner");
    }
    assert!(
        map.record_owner(
            OplogIndex::from_u64(9),
            &with_parent(anchored_start(2, 3), 11),
            false
        )
        .is_err()
    );

    // The invocation started at 2 closes at 12; the entries 9 to 11 inside it are no `Start`s.
    map.close(OplogIndex::from_u64(2), OplogIndex::from_u64(12), |_| false);
    map.commit_invocation_started(OplogIndex::from_u64(13), replayed_invocation_id());
    assert_eq!(
        map.record_owner(
            OplogIndex::from_u64(14),
            &with_parent(anchored_start(2, 3), 3),
            true
        ),
        Ok(invocation_owner(2, None)),
        "a parent pruned at its invocation's close gives way to the id"
    );
    for (entry, what) in [
        (
            with_parent(anchored_start(13, 0), 1),
            "the creation entry as a parent",
        ),
        (
            with_invocation_id(observational_start_now(1, None), 13, 0),
            "the creation entry as an observational owner",
        ),
        (
            with_parent(anchored_start(13, 0), 10),
            "an entry inside the closed invocation that is no Start, as a parent",
        ),
    ] {
        assert!(
            map.record_owner(OplogIndex::from_u64(14), &entry, false)
                .is_err(),
            "{what} was never pruned, so it is an orphan beside a resolved id"
        );
    }
}

/// Committing a `Start` whose invocation id, parent or observational owner is an orphan is a
/// divergence, and records no owner.
#[test]
fn commit_start_refuses_orphans() {
    let mut map = owner_map_of_one_invocation();
    map.commit_invocation_started(OplogIndex::from_u64(9), replayed_invocation_id());
    let index = OplogIndex::from_u64(10);
    for (entry, what) in [
        (anchored_start(3, 0), "an id anchored at an ordinary Start"),
        (owned_start_now(1), "an uncommitted parent"),
        (
            observational_start_now(1, None),
            "an uncommitted observational owner",
        ),
    ] {
        assert!(
            map.commit_start(index, &entry).is_err(),
            "{what} is a divergence"
        );
        assert_eq!(map.owner(index), None, "{what} records no owner");
    }
    map.commit_start(index, &owned_start_now(5)).unwrap();
    assert_eq!(map.owner(index), Some(invocation_owner(2, Some(4))));
}

#[test]
fn closed_set_handles_out_of_order_closes() {
    let mut map = owners::OwnerMap::default();
    for anchor in [10, 20, 30] {
        map.commit_invocation_started(OplogIndex::from_u64(anchor), replayed_invocation_id());
    }
    map.close(OplogIndex::from_u64(30), OplogIndex::from_u64(35), |_| {
        false
    });
    map.close(OplogIndex::from_u64(10), OplogIndex::from_u64(15), |_| {
        false
    });
    assert!(map.is_closed(OplogIndex::from_u64(10)));
    assert!(
        !map.is_closed(OplogIndex::from_u64(20)),
        "an anchor below a closed one is not closed by it"
    );
    assert!(map.is_closed(OplogIndex::from_u64(30)));
}

/// X starts at 2, claims a send `Start` at 3 and settles at 6. B starts at 7, and a store task
/// of X records a body-chunk `Start` at 8 under the send, numbered under X. X's close prunes the
/// send from the owner map, and the chunk still resolves to X through its invocation id: work of
/// an invocation that closed replays while another runs. B's task claims it and B closes
/// cleanly.
#[test]
#[test_r::timeout("30s")]
async fn a_child_under_a_pruned_parent_resolves_through_its_invocation_id() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        anchored_start(2, 0),
        end_for(3, 41),
        invocation_finished(),
        invocation_settled_for(replayed_invocation_id()),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        with_parent(anchored_start(2, 1), 3),
        end_for(8, 42),
        invocation_finished_for(other_invocation_id()),
        invocation_settled_for(other_invocation_id()),
    ])
    .await;
    let anchor_x = start_open_invocation(&rs).await;
    let send = claim_anchored(&rs, 2, 0).await;
    rs.await_resolution(send).await.unwrap();
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor_x, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(6))
    );

    let anchor_b = start_open_invocation(&rs).await;
    let ReplayStartClaimOutcome::Claimed { handle: chunk, .. } = rs
        .claim_start_or_replay_end(
            StartClaim::owned(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
                OplogIndex::from_u64(3),
            )
            .with_invocation_id(Some(DurableInvocationId::new(OplogIndex::from_u64(2), 1))),
        )
        .await
        .unwrap()
    else {
        panic!("the chunk Start is claimed");
    };
    assert_eq!(chunk.start_idx(), OplogIndex::from_u64(8));
    rs.await_resolution(chunk).await.unwrap();
    read_open_anchor_terminal(&rs, other_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor_b, &other_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(11))
    );
}

/// The history of [`a_child_under_a_pruned_parent_resolves_through_its_invocation_id`], with a chunk
/// `Start` that records the `End` at 4 as its parent. That entry lies inside the closed invocation,
/// and the recorded prefix holds no `Start` there, so the parent is an orphan, and committing the
/// chunk is a divergence.
#[test]
#[test_r::timeout("30s")]
async fn a_child_under_an_entry_that_is_no_start_is_a_divergence() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        anchored_start(2, 0),
        end_for(3, 41),
        invocation_finished(),
        invocation_settled_for(replayed_invocation_id()),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        with_parent(anchored_start(2, 1), 4),
        end_for(8, 42),
        invocation_finished_for(other_invocation_id()),
        invocation_settled_for(other_invocation_id()),
    ])
    .await;
    let anchor_x = start_open_invocation(&rs).await;
    let send = claim_anchored(&rs, 2, 0).await;
    rs.await_resolution(send).await.unwrap();
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    rs.close_invocation_anchor(anchor_x, &replayed_invocation_id())
        .await
        .unwrap();

    start_open_invocation(&rs).await;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        rs.claim_start_or_replay_end(
            StartClaim::owned(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
                OplogIndex::from_u64(4),
            )
            .with_invocation_id(Some(DurableInvocationId::new(OplogIndex::from_u64(2), 1))),
        ),
    )
    .await
    .expect("the claim must not hang");
    match result {
        Err(WorkerExecutorError::UnexpectedOplogEntry { divergence }) => assert!(
            divergence
                .actual
                .to_string()
                .contains("which is no committed Start"),
            "unexpected divergence: {divergence}"
        ),
        Err(other) => panic!("expected a divergence, got {other}"),
        Ok(_) => panic!("expected a divergence, got a claim outcome"),
    }
}

/// Replaying many closed invocations leaves no owner of their `Start`s in the owner map, whichever
/// path closes them. The first invocations record their result at the export's return and leave a
/// custom root `Start`, a child `Start` under it and their `End`s unclaimed; their settlement
/// closes them and folds those as abandoned records. The next ones keep the settled path: they
/// claim a `Start` and close at their terminal, at the invocation-boundary read. The last one
/// records its result at the return, leaves its `Start` unclaimed and has no recorded settlement:
/// the live invocation end releases the `Start` and closes it. A close keeps one record per invocation
/// and drops the owners of its `Start`s; the custom anchors stay, one per custom invocation.
#[test]
#[test_r::timeout("30s")]
async fn closed_invocations_leave_no_owners_in_the_owner_map() {
    const INVOCATIONS: usize = 20;
    let mut entries = vec![OplogEntry::recovery_succeeded()];
    for _ in 0..INVOCATIONS {
        let anchor = entries.len() as u64 + 1;
        entries.extend([
            unpinned_invocation_started(),
            with_invocation_id(custom_start("custom", 1, None, 0), anchor, 0),
            end_for(anchor + 1, 41),
            with_parent(anchored_start(anchor, 1), anchor + 1),
            end_for(anchor + 3, 42),
            invocation_finished(),
            invocation_settled_for(replayed_invocation_id()),
        ]);
    }
    let mut settled_path = Vec::new();
    for _ in 0..INVOCATIONS {
        let anchor = entries.len() as u64 + 1;
        settled_path.push(anchor);
        entries.extend([
            unpinned_invocation_started(),
            anchored_start(anchor, 0),
            end_for(anchor + 1, 43),
            invocation_finished(),
        ]);
    }
    // The last invocation leaves its `Start` unclaimed and has no recorded settlement: the live
    // run settles it.
    let last = entries.len() as u64 + 1;
    entries.extend([
        unpinned_invocation_started(),
        anchored_start(last, 0),
        end_for(last + 1, 44),
        invocation_finished(),
    ]);
    let rs = replay_state_over(entries).await;
    for _ in 0..INVOCATIONS {
        let anchor = start_open_invocation(&rs).await;
        read_open_anchor_terminal(&rs, replayed_invocation_id())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            rs.close_invocation_anchor(anchor, &replayed_invocation_id())
                .await
                .unwrap(),
            SettledAt::Recorded(_)
        ));
    }
    for anchor in settled_path {
        enter_invocation(&rs).await;
        let call = claim_anchored(&rs, anchor, 0).await;
        rs.await_resolution(call).await.unwrap();
        read_invocation_finished(&rs).await.unwrap().unwrap();
    }
    let last_anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert!(rs.has_unclaimed_retained_starts());
    rs.release_retained_starts_at_live_invocation_end(Some(last_anchor))
        .await
        .unwrap();
    let st = rs.cursor.state.lock().await;
    assert_eq!(st.owners.owner_count(), 0);
    assert_eq!(st.owners.identity_anchor_count(), INVOCATIONS);
    assert_eq!(st.owners.closed_invocation_count(), 2 * INVOCATIONS + 1);
    assert!(!st.owners.is_open(last_anchor));
    assert_eq!(st.starts.retained_len(), 0);
}

/// X starts at 2 and records an entity `Start` at 3, a `Start` under that body at 4 and a `Start`
/// at 5 with no body. X closes at 6 while 4 and 5 are retained, so their owners stay. Y starts at
/// 7 and closes at 8 after both left the retained set: the later close drops the owner of 5, and
/// keeps the owner of 4, whose body still decides a later `Start` under it.
#[test]
fn a_later_close_drops_released_owners_unless_a_body_encloses_them() {
    let mut map = owners::OwnerMap::default();
    map.commit_invocation_started(OplogIndex::from_u64(2), replayed_invocation_id());
    map.commit_start(
        OplogIndex::from_u64(3),
        &rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
    )
    .unwrap();
    map.commit_start(OplogIndex::from_u64(4), &owned_start_now(3))
        .unwrap();
    map.commit_start(OplogIndex::from_u64(5), &anchored_start(2, 0))
        .unwrap();
    map.close(OplogIndex::from_u64(2), OplogIndex::from_u64(6), |index| {
        index == OplogIndex::from_u64(4) || index == OplogIndex::from_u64(5)
    });
    assert_eq!(map.owner(OplogIndex::from_u64(3)), None);
    assert_eq!(
        map.owner(OplogIndex::from_u64(4)),
        Some(invocation_owner(2, Some(3)))
    );
    assert_eq!(
        map.owner(OplogIndex::from_u64(5)),
        Some(invocation_owner(2, None))
    );
    map.commit_invocation_started(OplogIndex::from_u64(7), other_invocation_id());
    map.close(OplogIndex::from_u64(7), OplogIndex::from_u64(8), |_| false);
    assert_eq!(
        map.owner(OplogIndex::from_u64(4)),
        Some(invocation_owner(2, Some(3))),
        "an owner with a body stays"
    );
    assert_eq!(
        map.owner(OplogIndex::from_u64(5)),
        None,
        "an owner without a body is dropped once released"
    );
}

/// The recorded run crashed between Finished and the settlement: the invocation settles at the
/// replay tail and keeps the owner of its retained `Start`. The live invocation end releases that
/// `Start` and, the invocation being closed already, drops its owner.
#[test]
#[test_r::timeout("30s")]
async fn the_live_end_after_a_replay_tail_settlement_drops_the_released_owner() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        anchored_start(2, 0),
        invocation_finished(),
        end_for(3, 41),
        anchored_start(2, 1),
        end_for(6, 42),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let call = claim_anchored(&rs, 2, 0).await;
    rs.await_resolution(call).await.unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::ReplayTail
    );
    assert_eq!(rs.cursor.state.lock().await.owners.owner_count(), 1);
    rs.release_retained_starts_at_live_invocation_end(Some(anchor))
        .await
        .unwrap();
    assert!(!rs.has_unclaimed_retained_starts());
    assert_eq!(rs.cursor.state.lock().await.owners.owner_count(), 0);
}

/// Claims the rejected tool invocation `Start` dispatched under `parent` and keeps its body
/// replaying until the returned guard settles it.
async fn claim_replaying_body(
    rs: &ReplayState,
    parent: u64,
) -> (
    ReplayCallHandle,
    crate::durable_host::concurrent::HistoricalReconstruction,
) {
    let mut handle = claim_rejected_tool_reconstruction(rs, OplogIndex::from_u64(parent)).await;
    let reconstruction = handle
        .take_historical_reconstruction()
        .expect("reconstruction guard");
    (handle, reconstruction)
}

fn body_call_claim(body: u64) -> StartClaim {
    StartClaim::owned(
        &HostFunctionName::MonotonicClockNow,
        &DurableFunctionType::ReadLocal,
        OplogIndex::from_u64(body),
    )
}

async fn claim_body_call(rs: &ReplayState, body: u64) -> ReplayCallHandle {
    let ReplayStartClaimOutcome::Claimed { handle, .. } = rs
        .claim_start_or_replay_end(body_call_claim(body))
        .await
        .unwrap()
    else {
        panic!("the call of the body started at {body} must be claimed");
    };
    handle
}

/// X's entity `Start` is retained because X's primary exited without dispatching it, and a body
/// record of it lies before the settlement. Nothing can dispatch that body anymore, so closing X
/// reports the record instead of waiting for it.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_does_not_wait_for_a_body_nobody_can_dispatch() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        entity_remove_retry_policy(4),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        rs.close_invocation_anchor(anchor, &replayed_invocation_id()),
    )
    .await
    .expect("closing an anchor must not wait for a body nobody can dispatch");
    assert!(
        matches!(
            result,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ),
        "expected a divergence, got {result:?}"
    );
}

/// The body started at 3 dispatched the entity `Start` at 4 and ended without claiming it. An
/// ordinary positional read at a record of the body started at 4 does not park on it: its
/// dispatcher can no longer run.
#[test]
#[test_r::timeout("30s")]
async fn ordinary_reader_does_not_park_on_an_undispatchable_retained_body() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(3)),
        entity_remove_retry_policy(4),
        end_for(4, 1),
        end_for(3, 1),
    ])
    .await;
    start_open_invocation(&rs).await;
    let (_dispatcher, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    reconstruction.body_settled();
    let result = tokio::time::timeout(Duration::from_secs(2), rs.get_oplog_entry(None))
        .await
        .expect("an ordinary read must not park on a body nobody can dispatch");
    assert!(
        matches!(
            result,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ),
        "expected a divergence, got {result:?}"
    );
}

/// A replaying body's call `Start`, `End` and `CompletionDelivered` lie before the settlement.
/// Closing the anchor waits at the marker until the body claims the call and consumes the
/// marker, then closes.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_waits_for_an_active_body_marker() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        invocation_finished(),
        owned_start_now(3),
        end_for(5, 42),
        delivered_for(5),
        end_for(3, 1),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    let (body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let invocation_id = replayed_invocation_id();
    let mut close = Box::pin(rs.close_invocation_anchor(anchor, &invocation_id));
    assert_pending(&mut close, "closing the anchor at an active body's marker").await;

    let call = claim_body_call(&rs, 3).await;
    assert_eq!(call.start_idx(), OplogIndex::from_u64(5));
    rs.await_resolution(call).await.unwrap();
    rs.await_completion_delivery(OplogIndex::from_u64(5), OplogIndex::from_u64(7), None)
        .await
        .unwrap()
        .acknowledge();
    rs.await_resolution(body).await.unwrap();
    reconstruction.body_settled();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), close)
            .await
            .expect("the close is decided once the body consumed its marker")
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(9))
    );
}

/// X's body ended without claiming its closed child `Start`. The child belongs to X, nothing can
/// claim it anymore, so X's close folds it instead of leaving it retained.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_folds_a_closed_child_of_a_claimed_entity_start() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        with_invocation_id(owned_start_now(3), 3, 0),
        end_for(4, 42),
        end_for(3, 1),
        invocation_finished(),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    let (body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    reconstruction.body_settled();
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    rs.await_resolution(body).await.unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(8))
    );
    assert!(
        !rs.has_unclaimed_retained_starts(),
        "the closed child of the ended body is folded at the close"
    );
}

/// A replaying body's stream observation lies before the settlement. Closing the anchor waits at
/// the observation until the body consumes it, then closes.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_waits_for_an_active_body_stream_observation() {
    let mut entries = attachment_terminal_prefix();
    entries.extend([
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(4)),
        invocation_finished(),
        attachment_terminal_observation(false, Some(OplogIndex::from_u64(5))),
        end_for(5, 1),
        invocation_settled_for(replayed_invocation_id()),
    ]);
    let rs = replay_state_over(entries).await;
    let terminal = rs
        .claim_concurrent_start(
            &HostFunctionName::GolemToolOutputFinish,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    rs.await_resolution(terminal).await.unwrap();
    let anchor = start_open_invocation(&rs).await;
    let (body, mut reconstruction) = claim_replaying_body(&rs, 4).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let invocation_id = replayed_invocation_id();
    let mut close = Box::pin(rs.close_invocation_anchor(anchor, &invocation_id));
    assert_pending(
        &mut close,
        "closing the anchor at an active body's stream observation",
    )
    .await;

    rs.await_stream_observation(OplogIndex::from_u64(7))
        .await
        .unwrap()
        .acknowledge();
    rs.await_resolution(body).await.unwrap();
    reconstruction.body_settled();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), close)
            .await
            .expect("the close is decided once the body consumed its stream observation")
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(9))
    );
}

/// X's custom durable invocation completed without claiming a closed `Start` numbered under it.
/// The `Start` belongs to X, nothing can claim it anymore, so X's close folds it instead of
/// leaving it retained.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_folds_a_closed_start_numbered_under_a_claimed_custom_root() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        with_invocation_id(custom_start("outer", 1, None, 0), 2, 0),
        with_invocation_id(start_now(), 3, 0),
        end_for(4, 42),
        custom_end(3, 10),
        invocation_finished(),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    let custom = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("outer".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        DurableInvocationId::new(OplogIndex::from_u64(2), 0),
    )
    .await
    .unwrap();
    assert!(matches!(
        rs.await_resolution_outcome(custom.handle).await.unwrap(),
        ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. })
            if end_idx == OplogIndex::from_u64(6)
    ));
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(8))
    );
    assert!(
        !rs.has_unclaimed_retained_starts(),
        "the closed Start numbered under the completed custom root is folded at the close"
    );
}

/// A root `Start` with no invocation id inside an invocation is agent-level work: an unowned
/// claim replays it.
#[test]
#[test_r::timeout("30s")]
async fn an_idless_root_start_inside_an_invocation_is_agent_level_work() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        start_now(),
        end_for(3, 42),
    ])
    .await;
    start_open_invocation(&rs).await;
    let result = rs
        .claim_start_or_replay_end(StartClaim::unowned(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        ))
        .await;
    match result.expect("an unowned claim replays the agent-level Start") {
        ReplayStartClaimOutcome::Claimed { handle, .. } => {
            assert_eq!(handle.start_idx(), OplogIndex::from_u64(3));
            rs.await_resolution(handle).await.unwrap();
        }
        _ => panic!("the unowned claim must replay the agent-level Start"),
    }
}

/// No producer appends an entity body record before its entity `Start`: such a record is an
/// orphan, and a positional read at it reports it instead of waiting for the later `Start`.
#[test]
#[test_r::timeout("30s")]
async fn a_body_record_before_its_entity_start_is_a_divergence() {
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        anchored_remove_retry_policy(3),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(1)),
        end_for(3, 1),
        remove_retry_policy(),
    ])
    .await;
    let result = tokio::time::timeout(Duration::from_secs(2), rs.get_oplog_entry(None))
        .await
        .expect("a record before its entity Start must not park the reader");
    assert!(
        matches!(
            result,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ),
        "expected a divergence, got {result:?}"
    );
}

/// A closed `Start` of X under X's replaying body lies before X's settlement. The close waits
/// for the body instead of folding it, and the body claims it.
#[test]
#[test_r::timeout("30s")]
async fn a_record_of_the_closing_invocation_under_an_active_body_waits() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        invocation_finished(),
        owned_start_now(3),
        end_for(5, 42),
        end_for(3, 1),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    let (body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let invocation_id = replayed_invocation_id();
    let mut close = Box::pin(rs.close_invocation_anchor(anchor, &invocation_id));
    assert_pending(
        &mut close,
        "closing the anchor under an active body's record",
    )
    .await;

    let call = claim_body_call(&rs, 3).await;
    assert_eq!(call.start_idx(), OplogIndex::from_u64(5));
    rs.await_resolution(call).await.unwrap();
    rs.await_resolution(body).await.unwrap();
    reconstruction.body_settled();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), close)
            .await
            .expect("the close is decided once the body claimed its record")
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(8))
    );
}

/// X and Y are both open, and a `Start` of Y's replaying body lies before X's settlement. X's
/// close keeps it retained for Y's body.
#[test]
#[test_r::timeout("30s")]
async fn two_open_anchors_keep_the_other_invocations_active_body_entry() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(4)),
        owned_start_now(5),
        end_for(6, 42),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor_x = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    start_open_invocation(&rs).await;
    let (_body, mut reconstruction) = claim_replaying_body(&rs, 4).await;
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(2),
            rs.close_invocation_anchor(anchor_x, &replayed_invocation_id()),
        )
        .await
        .expect("closing X does not wait for Y's body")
        .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(8))
    );
    assert!(
        rs.has_unclaimed_retained_starts(),
        "Y's body record stays retained"
    );
    let call = claim_body_call(&rs, 5).await;
    assert_eq!(call.start_idx(), OplogIndex::from_u64(6));
    reconstruction.body_settled();
}

fn fork_end(start_index: u64) -> OplogEntry {
    OplogEntry::End {
        timestamp: Timestamp::now_utc(),
        start_index: OplogIndex::from_u64(start_index),
        response: Some(OplogPayload::Inline(Box::new(HostResponse::GolemApiFork(
            HostResponseGolemApiFork {
                forked_agent_id: Some(AgentId::from_parts(7, 1)),
                result: Ok(ForkResult::Forked),
            },
        )))),
        forced_commit: false,
        span_finished: None,
        span_attributes: None,
        tool_contract: None,
    }
}

/// A fork of X is recorded after X's terminal and before a positional record of X's background
/// work. The positional reader retains it instead of parking on it, and X's guest claims it by
/// identity later.
#[test]
#[test_r::timeout("30s")]
async fn a_fork_of_an_open_invocation_is_retained_and_claimed_by_identity() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        with_invocation_id(fork_start(), 2, 0),
        fork_end(4),
        remove_retry_policy(),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let (index, _) = tokio::time::timeout(Duration::from_secs(2), rs.get_oplog_entry(None))
        .await
        .expect("the positional read retains the fork instead of parking on it")
        .unwrap();
    assert_eq!(index, OplogIndex::from_u64(6));
    let ReplayStartClaimOutcome::Claimed { handle, .. } = rs
        .claim_start_or_replay_end(
            StartClaim::unowned(
                &HostFunctionName::GolemApiFork,
                &DurableFunctionType::WriteRemote,
            )
            .with_invocation_id(Some(DurableInvocationId::new(OplogIndex::from_u64(2), 0))),
        )
        .await
        .unwrap()
    else {
        panic!("the fork is claimed by identity");
    };
    assert_eq!(handle.start_idx(), OplogIndex::from_u64(4));
    rs.await_resolution(handle).await.unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::Recorded(OplogIndex::from_u64(7))
    );
}

/// X's guest never claims its fork. The close folds nothing and reports the fork.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_folds_nothing_and_rejects_an_unclaimed_own_fork() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        with_invocation_id(fork_start(), 2, 0),
        fork_end(4),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let error = rs
        .close_invocation_anchor(anchor, &replayed_invocation_id())
        .await
        .expect_err("an unclaimed fork of the closing invocation is a divergence");
    assert!(
        error.to_string().contains("GolemApiFork"),
        "unexpected error: {error}"
    );
}

/// The replay of an at-return invocation reaches the tail with a closed `Start` of the
/// invocation under a replaying body, and another closed `Start` of the invocation. The live
/// end releases the second and keeps the first for the body.
#[test]
#[test_r::timeout("30s")]
async fn live_end_keeps_a_record_of_an_active_body() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        owned_start_now(4),
        end_for(5, 42),
        anchored_start(2, 1),
        end_for(7, 43),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    let (_body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::ReplayTail
    );
    rs.release_retained_starts_at_live_invocation_end(Some(anchor))
        .await
        .unwrap();
    assert!(
        rs.has_unclaimed_retained_starts(),
        "the active body's record stays retained"
    );
    assert!(
        !matches!(
            rs.claim_start_or_replay_end(anchored_claim(2, 1))
                .await
                .unwrap(),
            ReplayStartClaimOutcome::Claimed { .. }
        ),
        "the invocation's own closed Start is released"
    );
    let call = claim_body_call(&rs, 4).await;
    assert_eq!(call.start_idx(), OplogIndex::from_u64(5));
    reconstruction.body_settled();
    assert!(!rs.has_unclaimed_retained_starts());
}

/// A settled-path invocation reaches its terminal with a retained `Start` under a body that can
/// still claim it. The boundary read cannot wait for the body, so it reports a divergence.
#[test]
#[test_r::timeout("30s")]
async fn settled_path_boundary_wait_is_a_divergence() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        owned_start_now(3),
        end_for(4, 42),
        invocation_finished(),
    ])
    .await;
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("an invocation starts");
    let (_body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    let result = tokio::time::timeout(Duration::from_secs(2), read_invocation_finished(&rs))
        .await
        .expect("the boundary read never waits");
    assert!(
        matches!(
            result,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ),
        "expected a divergence, got {result:?}"
    );
    reconstruction.body_settled();
}

/// The replay of an at-return invocation reaches the tail with an unclaimed fork. The live end
/// reports it.
#[test]
#[test_r::timeout("30s")]
async fn live_end_rejects_an_unclaimed_fork() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        with_invocation_id(fork_start(), 2, 0),
        fork_end(4),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::ReplayTail
    );
    let error = rs
        .release_retained_starts_at_live_invocation_end(Some(anchor))
        .await
        .expect_err("an unclaimed fork at the live end is a divergence");
    assert!(
        error.to_string().contains("GolemApiFork"),
        "unexpected error: {error}"
    );
}

/// A settled-path invocation A ends at 3, and B starts at 4. A store task of A records a `Start`
/// with A's invocation id while B runs. The `Start` is A's, so B's close keeps it for A's task,
/// whether a task claimed it or not, and whether it is closed or not: work of a closed
/// invocation holds only idle, never another invocation's settlement.
#[test]
#[test_r::timeout("30s")]
async fn store_task_records_of_a_settled_path_invocation_stay_retained_at_a_later_close() {
    for (claimed, closed) in [(true, true), (false, true), (false, false)] {
        let mut entries = vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            invocation_finished(),
            invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
            anchored_start(2, 0),
        ];
        if closed {
            entries.push(end_for(5, 42));
        }
        entries.push(invocation_finished_for(other_invocation_id()));
        entries.push(invocation_settled_for(other_invocation_id()));
        let settled = entries.len() as u64;
        let rs = replay_state_over(entries).await;
        rs.get_oplog_entry_agent_invocation_started()
            .await
            .unwrap()
            .expect("A starts");
        read_invocation_finished(&rs).await.unwrap().unwrap();
        let anchor_b = start_open_invocation(&rs).await;
        if claimed {
            let call = claim_anchored(&rs, 2, 0).await;
            rs.await_resolution(call).await.unwrap();
        }
        read_open_anchor_terminal(&rs, other_invocation_id())
            .await
            .unwrap()
            .unwrap();
        let closed_b = rs
            .close_invocation_anchor(anchor_b, &other_invocation_id())
            .await;
        assert_eq!(
            closed_b.unwrap(),
            SettledAt::Recorded(OplogIndex::from_u64(settled)),
            "claimed: {claimed}, closed: {closed}"
        );
        assert_eq!(
            rs.has_unclaimed_retained_starts(),
            !claimed,
            "B's close keeps A's unclaimed Start; claimed: {claimed}, closed: {closed}"
        );
    }
}

/// The same store-task record when B reaches the replay tail: the live end checks it against
/// A, and releases it when it is closed and reports it when it is not.
#[test]
#[test_r::timeout("30s")]
async fn store_task_records_of_a_settled_path_invocation_are_checked_at_the_live_end() {
    for closed in [true, false] {
        let mut entries = vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            invocation_finished(),
            invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
            anchored_start(2, 0),
        ];
        if closed {
            entries.push(end_for(5, 42));
        }
        let rs = replay_state_over(entries).await;
        rs.get_oplog_entry_agent_invocation_started()
            .await
            .unwrap()
            .expect("A starts");
        read_invocation_finished(&rs).await.unwrap().unwrap();
        rs.get_oplog_entry_agent_invocation_started()
            .await
            .unwrap()
            .expect("B starts");
        assert!(matches!(
            rs.claim_start_or_replay_end(anchored_claim(4, 0))
                .await
                .unwrap(),
            ReplayStartClaimOutcome::ReplayEnded
        ));
        assert!(rs.has_unclaimed_retained_starts());
        let released = rs
            .release_retained_starts_at_live_invocation_end(Some(OplogIndex::from_u64(4)))
            .await;
        if closed {
            released.unwrap();
            assert!(!rs.has_unclaimed_retained_starts());
        } else {
            assert!(
                matches!(
                    released,
                    Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
                ),
                "an unclosed unclaimed Start of A is a divergence at the live end"
            );
        }
    }
}

/// Invocations A (started at 2) and B (started at 3) overlap, and each records a closed `Start`
/// that A's later call retains. The live end of either releases its own `Start` and keeps the
/// other's for its owner, whichever of them started last.
#[test]
#[test_r::timeout("30s")]
async fn the_live_end_of_an_invocation_releases_only_its_own_retained_starts() {
    for (ending, other) in [(2, 3), (3, 2)] {
        let rs = replay_state_over(vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
            invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
            anchored_start(2, 0),
            end_for(4, 42),
            anchored_start(3, 0),
            end_for(6, 43),
            anchored_start(2, 1),
            end_for(8, 44),
        ])
        .await;
        for invocation in ["A", "B"] {
            rs.get_oplog_entry_agent_invocation_started()
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{invocation} starts"));
        }
        let call = claim_anchored(&rs, 2, 1).await;
        rs.await_resolution(call).await.unwrap();
        rs.release_retained_starts_at_live_invocation_end(Some(OplogIndex::from_u64(ending)))
            .await
            .unwrap();
        assert!(
            !matches!(
                rs.claim_start_or_replay_end(anchored_claim(ending, 0))
                    .await
                    .unwrap(),
                ReplayStartClaimOutcome::Claimed { .. }
            ),
            "the Start of the ending invocation {ending} is released"
        );
        assert!(
            matches!(
                rs.claim_start_or_replay_end(anchored_claim(other, 0))
                    .await
                    .unwrap(),
                ReplayStartClaimOutcome::Claimed { .. }
            ),
            "the Start of the open invocation {other} stays retained when {ending} ends"
        );
    }
}

/// After the live end of the invocation that reached the tail, no retained `Start` is left, so
/// later durable calls are live without a replay admission.
#[test]
#[test_r::timeout("30s")]
async fn retained_set_is_empty_after_each_close_so_durable_calls_become_live() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        anchored_start(2, 0),
        end_for(4, 42),
    ])
    .await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rs.close_invocation_anchor(anchor, &replayed_invocation_id())
            .await
            .unwrap(),
        SettledAt::ReplayTail
    );
    assert!(rs.has_unclaimed_retained_starts());
    rs.release_retained_starts_at_live_invocation_end(Some(anchor))
        .await
        .unwrap();
    assert!(!rs.has_unclaimed_retained_starts());
}

/// A body with a recorded `Cancelled` claimed every call it recorded. A further call it makes
/// would have been issued after its recorded cancellation point, so its claim waits while the
/// body replays instead of reporting the replay end or a divergence. Once the body settled, a
/// claim under it, such as the disposal of one of its resources, is decided as before: here, as
/// a divergence.
#[test]
#[test_r::timeout("30s")]
async fn cancelled_body_claim_past_its_recorded_calls_parks_until_abort() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        owned_start_now(3),
        end_for(4, 42),
        cancelled_for(3),
        invocation_finished(),
    ])
    .await;
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("an invocation starts");
    let (body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    let call = claim_body_call(&rs, 3).await;
    assert_eq!(call.start_idx(), OplogIndex::from_u64(4));
    rs.await_resolution(call).await.unwrap();
    assert!(matches!(
        rs.await_resolution(body).await.unwrap(),
        Resolution::Cancelled { .. }
    ));
    let mut past = Box::pin(rs.claim_start_or_replay_end(body_call_claim(3)));
    assert_parked(
        &mut past,
        "a claim past the recorded calls of a cancelled body",
    )
    .await;
    reconstruction.body_settled();
    let decided = tokio::time::timeout(Duration::from_secs(2), past)
        .await
        .expect("the claim is decided once the body settled");
    let Err(error) = decided else {
        panic!("a claim under a settled body that matches no Start is a divergence");
    };
    let divergence = divergence_of(&error);
    assert_eq!(divergence.oplog_index, OplogIndex::from_u64(7), "{error}");
    assert_eq!(divergence.expected, ReplayStep::invocation_end(), "{error}");
    assert_eq!(
        host_call_of(&divergence.actual).function_name,
        HostFunctionName::MonotonicClockNow.to_string()
    );
}

/// A body with a recorded `Cancelled` left a closed call that the cursor retained before its
/// `Cancelled`. The abort waits until the body claimed it, and then nothing of the body stays
/// retained.
#[test]
#[test_r::timeout("30s")]
async fn a_cancelled_body_claims_its_closed_records_before_the_abort() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        owned_start_now(3),
        end_for(4, 42),
        cancelled_for(3),
        invocation_finished(),
    ])
    .await;
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("an invocation starts");
    let (body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    let (index, _) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(index, OplogIndex::from_u64(7));
    assert!(matches!(
        rs.await_resolution(body).await.unwrap(),
        Resolution::Cancelled { .. }
    ));
    assert_eq!(
        rs.retained_record_of_body(OplogIndex::from_u64(3))
            .await
            .unwrap(),
        Some(OplogIndex::from_u64(4))
    );
    let mut claimed = Box::pin(rs.await_body_records_claimed(OplogIndex::from_u64(3)));
    assert_pending(&mut claimed, "the abort of a body with unclaimed records").await;

    let call = claim_body_call(&rs, 3).await;
    assert_eq!(call.start_idx(), OplogIndex::from_u64(4));
    rs.await_resolution(call).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), claimed)
        .await
        .expect("the records are claimed")
        .unwrap();
    assert!(!rs.has_unclaimed_retained_starts());
    reconstruction.body_settled();
}

/// A body with a recorded `Cancelled` claims its unclosed `LeaveIncompleteOnDrop` call before the
/// abort. While the body replays the resolution never reports the call as incomplete, which would
/// let the body repair it live before the abort drops it. Nothing of the body stays retained, so
/// the live end has nothing to report. Once the body settled, a resolution is decided as before.
#[test]
#[test_r::timeout("30s")]
async fn cancelled_body_claim_of_unclosed_start_does_not_continue_live() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        owned_start_now(3),
        cancelled_for(3),
    ])
    .await;
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("an invocation starts");
    let (body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    let call = claim_body_call(&rs, 3).await;
    assert_eq!(call.start_idx(), OplogIndex::from_u64(4));
    assert!(matches!(
        rs.await_resolution(body).await.unwrap(),
        Resolution::Cancelled { .. }
    ));
    assert!(rs.at_replay_tail());
    let mut outcome = Box::pin(rs.await_resolution_outcome(call));
    assert_parked(
        &mut outcome,
        "the unclosed call of a body with a recorded Cancelled",
    )
    .await;
    tokio::time::timeout(
        Duration::from_secs(2),
        rs.await_body_records_claimed(OplogIndex::from_u64(3)),
    )
    .await
    .expect("the body claimed its records")
    .unwrap();
    reconstruction.body_settled();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), outcome)
            .await
            .expect("the resolution is decided once the body settled")
            .unwrap(),
        ResolutionOutcome::Incomplete
    ));
    rs.release_retained_starts_at_live_invocation_end(Some(OplogIndex::from_u64(2)))
        .await
        .unwrap();
    assert!(!rs.has_unclaimed_retained_starts());
}

/// X starts at 2 and claims its `Start` at 3; X closes at 5 and its close prunes 3 from the owner
/// map. Y starts at 6. A `Start` at 7 records the committed `Start` at 3 as its parent and no
/// invocation id. The parent is pruned, so it is no orphan, and the `Start` is agent-level work:
/// its invocation closed. A parent that is not pruned stays an orphan.
#[test]
fn a_child_of_a_pruned_parent_without_an_id_is_agent_level_work() {
    let mut map = owners::OwnerMap::default();
    map.commit_invocation_started(OplogIndex::from_u64(2), replayed_invocation_id());
    map.commit_start(OplogIndex::from_u64(3), &anchored_start(2, 0))
        .unwrap();
    map.close(OplogIndex::from_u64(2), OplogIndex::from_u64(5), |_| false);
    map.commit_invocation_started(OplogIndex::from_u64(6), replayed_invocation_id());
    let child = owned_start_now(3);
    assert_eq!(
        map.record_owner(OplogIndex::from_u64(7), &child, true),
        Ok(owners::RecordOwner::AGENT_LEVEL),
        "a pruned parent is an earlier committed Start of a closed invocation"
    );
    for (parent, what) in [
        (8, "a forward parent"),
        (1, "the creation entry"),
        (4, "an entry inside the closed invocation that is no Start"),
    ] {
        assert!(
            map.record_owner(OplogIndex::from_u64(7), &owned_start_now(parent), false)
                .is_err(),
            "{what} was never pruned, so it stays an orphan"
        );
    }
}

/// A body `Start` recorded after the recorded `Cancelled` of its entity body is corrupt history.
/// Replay reports a corrupt recorded history as a divergence instead of panicking.
#[test]
#[test_r::timeout("30s")]
async fn a_body_record_after_its_recorded_cancellation_is_a_divergence() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        cancelled_for(3),
        owned_start_now(3),
        end_for(5, 42),
        invocation_finished(),
    ])
    .await;
    rs.get_oplog_entry_agent_invocation_started()
        .await
        .unwrap()
        .expect("an invocation starts");
    let outcome = std::panic::AssertUnwindSafe(async {
        let (body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
        let result = tokio::time::timeout(Duration::from_secs(2), read_invocation_finished(&rs))
            .await
            .expect("the read must not hang");
        drop(body);
        reconstruction.body_settled();
        result
    });
    let result = futures::FutureExt::catch_unwind(outcome).await;
    match result {
        Ok(result) => assert!(
            matches!(
                result,
                Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
            ),
            "expected a divergence, got {result:?}"
        ),
        Err(panic) => {
            let message = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            panic!(
                "replay panicked on recorded history instead of reporting a divergence: {message}"
            );
        }
    }
}

/// The `<scope:transaction>` `Start` that `begin_transaction_function` (`calls.rs`) records for an
/// RDBMS transaction begun inside a custom durable invocation, with `observer` as its
/// observational owner. The guest task is observed by the custom invocation, so the scope records
/// no invocation id.
fn transaction_scope_start_inside_custom_invocation(observer: Option<u64>) -> OplogEntry {
    OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name: HostFunctionName::Custom("<scope:transaction>".to_string()),
        invocation_id: None,
        observational_owner: observer.map(OplogIndex::from_u64),
        request: None,
        durable_function_type: DurableFunctionType::WriteRemote,
        span_started: None,
        denial: None,
        creation_record: None,
        tool_contract: None,
    }
}

async fn replay_custom_invocation_with_transaction(
    observer: Option<u64>,
) -> Result<Option<AgentInvocationResult>, WorkerExecutorError> {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        custom_start("custom-op", 1, None, 0),
        observational_start_now(3, None),
        end_for(4, 1),
        transaction_scope_start_inside_custom_invocation(observer),
        batched_scope_end(6),
        custom_end(3, 1),
        invocation_finished(),
    ])
    .await;
    enter_invocation(&rs).await;
    let claimed = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("custom-op".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(0),
    )
    .await?;
    rs.await_resolution(claimed.handle).await?;
    tokio::time::timeout(Duration::from_secs(2), read_invocation_finished(&rs))
        .await
        .expect("the terminal read must not hang")
}

/// A transaction begun inside a custom durable invocation records the custom invocation as the
/// observational owner of its `<scope:transaction>` `Start`, and that history replays.
#[test]
#[test_r::timeout("30s")]
async fn transaction_scope_observed_by_its_custom_invocation_replays() {
    let result = replay_custom_invocation_with_transaction(Some(3)).await;
    assert!(
        matches!(result, Ok(Some(_))),
        "an observed transaction scope replays: {result:?}"
    );
}

/// A `<scope:transaction>` `Start` inside a custom durable invocation that records no parent,
/// invocation id or observational owner is agent-level work, not the custom invocation's: the
/// invocation's close keeps it for that work, and the invocation's terminal replays.
#[test]
#[test_r::timeout("30s")]
async fn transaction_scope_without_an_owner_inside_a_custom_invocation_is_agent_level_work() {
    let result = replay_custom_invocation_with_transaction(None).await;
    assert!(
        matches!(result, Ok(Some(_))),
        "an unowned transaction scope is agent-level work: {result:?}"
    );
}

/// A retaining read that reaches a `Start` whose parent is no committed `Start` reports the
/// divergence before it retains the `Start`, so a later read reports the same divergence instead
/// of finding the `Start` already retained.
#[test]
#[test_r::timeout("30s")]
async fn an_orphaned_retained_start_is_the_same_divergence_on_every_read() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        owned_start_now(1),
        invocation_finished(),
    ])
    .await;
    enter_invocation(&rs).await;
    let mut errors = Vec::new();
    for _ in 0..2 {
        let result = tokio::time::timeout(Duration::from_secs(2), read_invocation_finished(&rs))
            .await
            .expect("the read must not hang");
        match result {
            Err(error @ WorkerExecutorError::UnexpectedOplogEntry { .. }) => {
                errors.push(error.to_string())
            }
            other => panic!("expected a divergence, got {other:?}"),
        }
    }
    assert!(
        errors[0].contains("the Start at 3 references 1"),
        "{}",
        errors[0]
    );
    assert_eq!(
        errors[0], errors[1],
        "every read reports the same divergence"
    );
    assert!(!rs.has_unclaimed_retained_starts());
}

/// [`a_body_record_after_its_recorded_cancellation_is_a_divergence`] with the invocation closing
/// between the recorded `Cancelled` of the entity body and the body record: X starts at 2, its
/// entity body at 3 is cancelled at 4, and X finishes at 5. Y starts at 6, and a `Start` at 7
/// records the cancelled body at 3 as its parent. The body record follows
/// the recorded cancellation of its body, which is corrupt history: the close keeps the body's
/// entity anchor, so replay reports a divergence.
#[test]
#[test_r::timeout("30s")]
async fn a_body_record_after_its_cancellation_in_a_closed_invocation_is_a_divergence() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        cancelled_for(3),
        invocation_finished(),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        owned_start_now(3),
        end_for(7, 42),
        invocation_finished_for(other_invocation_id()),
    ])
    .await;
    enter_invocation(&rs).await;
    let (body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    assert!(matches!(
        rs.await_resolution(body).await.unwrap(),
        Resolution::Cancelled { .. }
    ));
    reconstruction.body_settled();
    tokio::time::timeout(Duration::from_secs(2), read_invocation_finished(&rs))
        .await
        .expect("X's terminal read must not hang")
        .unwrap()
        .expect("X finishes");
    enter_invocation(&rs).await;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        rs.get_oplog_entry_agent_invocation_finished(&other_invocation_id()),
    )
    .await
    .expect("Y's terminal read must not hang");
    assert!(
        matches!(
            result,
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. })
        ),
        "a body record after the recorded cancellation of its body must be a divergence, got \
         {result:?}"
    );
}

/// X starts at 2 and claims a custom root at 3, which ends at 4; X finishes at 5. Y starts at 6,
/// and a `Start` at 7 is numbered under the custom root at 3 (its invocation id is anchored
/// there). The close keeps the custom anchor, so the id resolves to the root, and X owns the
/// `Start`: the history replays.
#[test]
#[test_r::timeout("30s")]
async fn a_call_numbered_under_a_custom_root_of_a_closed_invocation_replays() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        custom_start("custom-op", 1, None, 0),
        custom_end(3, 1),
        invocation_finished(),
        invocation_started_for(other_invocation_id(), test_invocation_wallet_pin()),
        with_invocation_id(start_now(), 3, 1),
        end_for(7, 42),
        invocation_finished_for(other_invocation_id()),
    ])
    .await;
    enter_invocation(&rs).await;
    let claimed = claim_custom_start(
        &rs,
        &HostFunctionName::Custom("custom-op".to_string()),
        &DurableFunctionType::ReadRemote,
        None,
        test_invocation_id(0),
    )
    .await
    .unwrap();
    rs.await_resolution(claimed.handle).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), read_invocation_finished(&rs))
        .await
        .expect("X's terminal read must not hang")
        .unwrap()
        .expect("X finishes");
    enter_invocation(&rs).await;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        rs.get_oplog_entry_agent_invocation_finished(&other_invocation_id()),
    )
    .await
    .expect("Y's terminal read must not hang");
    assert!(
        matches!(result, Ok(Some(_))),
        "a call numbered under a closed custom root replays, got {result:?}"
    );
}

fn ordering_point(anchor: u64, point: u64) -> OplogEntry {
    OplogEntry::FilesystemOrderingPoint {
        timestamp: Timestamp::now_utc(),
        anchor: OplogIndex::from_u64(anchor),
        point,
    }
}

async fn claim_completed_clock_read(rs: &ReplayState, expected_start: u64) {
    let handle = rs
        .claim_concurrent_start(
            &HostFunctionName::MonotonicClockNow,
            &DurableFunctionType::ReadLocal,
        )
        .await
        .unwrap();
    assert_eq!(handle.start_idx(), OplogIndex::from_u64(expected_start));
    assert!(matches!(
        rs.await_resolution(handle).await.unwrap(),
        Resolution::Completed { .. }
    ));
}

#[test]
#[test_r::timeout("10s")]
async fn filesystem_ordering_points_replay_in_their_recorded_order() {
    // A's point is recorded before B's, so B's operation waits while A's marker is at the head,
    // and again while A's barrier holds the cursor at it; no positional reader passes either.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 1),
        start_now(),
        end_for(4, 2),
        ordering_point(2, 0),
        ordering_point(4, 0),
        remove_retry_policy(),
    ])
    .await;
    claim_completed_clock_read(&rs, 2).await;
    claim_completed_clock_read(&rs, 4).await;

    let mut b = Box::pin(rs.await_filesystem_ordering_point(OplogIndex::from_u64(4), 0));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut b)
            .await
            .is_err(),
        "B's ordering point waits while A's marker is at the head"
    );
    let mut positional = Box::pin(rs.get_oplog_entry(None));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut positional)
            .await
            .is_err(),
        "a positional reader does not take a reserved ordering point"
    );

    let OrderingPointReplay::Recorded(a) = rs
        .await_filesystem_ordering_point(OplogIndex::from_u64(2), 0)
        .await
        .unwrap()
    else {
        panic!("A's ordering point is recorded");
    };
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(6));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut b)
            .await
            .is_err(),
        "B's ordering point waits until A's ordering point ends"
    );
    a.acknowledge();

    let OrderingPointReplay::Recorded(b) = b.await.unwrap() else {
        panic!("B's ordering point is recorded");
    };
    assert_eq!(rs.last_replayed_index(), OplogIndex::from_u64(7));
    b.acknowledge();
    let (index, entry) = positional.await.unwrap();
    assert_eq!(index, OplogIndex::from_u64(8));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
}

#[test]
#[test_r::timeout("10s")]
async fn a_filesystem_ordering_point_without_a_marker_continues_live_at_the_natural_tail() {
    // The recorded run reached point 0 of the operation and stopped before point 1.
    let rs = replay_state_over(vec![
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        end_for(2, 1),
        ordering_point(2, 0),
    ])
    .await;
    claim_completed_clock_read(&rs, 2).await;

    let mut next = Box::pin(rs.await_filesystem_ordering_point(OplogIndex::from_u64(2), 1));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut next)
            .await
            .is_err(),
        "an unrecorded point waits for the recorded points before the tail"
    );
    let OrderingPointReplay::Recorded(first) = rs
        .await_filesystem_ordering_point(OplogIndex::from_u64(2), 0)
        .await
        .unwrap()
    else {
        panic!("point 0 is recorded");
    };
    first.acknowledge();
    assert!(matches!(next.await.unwrap(), OrderingPointReplay::Live));
}

/// The recorded history of a tool that removes its private directories: the body ended at
/// `terminal`, the ordering point of the removal is anchored at the entity `Start`, and the
/// invocation settled after it.
async fn replay_of_an_entity_ordering_point(terminal: OplogEntry) -> ReplayState {
    replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        invocation_finished(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        terminal,
        ordering_point(4, 0),
        invocation_settled_for(replayed_invocation_id()),
    ])
    .await
}

/// The ordering point of an entity `Start` follows the entity's terminal, so its body settled
/// already. Closing the anchor waits for it while the reconstruction of the entity is held, and
/// closes after the ordering point ended.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_waits_for_the_ordering_point_of_a_held_entity() {
    for terminal in [end_for(4, 42), cancelled_with_partial_for(4, 42)] {
        let rs = replay_of_an_entity_ordering_point(terminal).await;
        let anchor = start_open_invocation(&rs).await;
        read_open_anchor_terminal(&rs, replayed_invocation_id())
            .await
            .unwrap()
            .unwrap();
        let (body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
        reconstruction.body_settled();
        rs.await_resolution(body).await.unwrap();

        let invocation_id = replayed_invocation_id();
        let mut close = Box::pin(rs.close_invocation_anchor(anchor, &invocation_id));
        assert_pending(&mut close, "closing the anchor behind the ordering point").await;
        let OrderingPointReplay::Recorded(point) = rs
            .await_filesystem_ordering_point(OplogIndex::from_u64(4), 0)
            .await
            .unwrap()
        else {
            panic!("the ordering point of the entity is recorded");
        };
        assert_pending(&mut close, "closing the anchor before the point ended").await;
        point.acknowledge();
        drop(reconstruction);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), close)
                .await
                .expect("the close is decided once the ordering point ended")
                .unwrap(),
            SettledAt::Recorded(OplogIndex::from_u64(7))
        );
    }
}

/// Nothing consumes the ordering point of an entity whose reconstruction ended.
#[test]
#[test_r::timeout("30s")]
async fn closing_an_anchor_rejects_the_ordering_point_of_a_released_entity() {
    let rs = replay_of_an_entity_ordering_point(end_for(4, 42)).await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let (body, reconstruction) = claim_replaying_body(&rs, 2).await;
    rs.await_resolution(body).await.unwrap();
    drop(reconstruction);
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        rs.close_invocation_anchor(anchor, &replayed_invocation_id()),
    )
    .await
    .expect("the close must not wait for a released entity")
    .expect_err("an ordering point nothing consumes is a divergence");
    assert!(
        error.to_string().contains("FilesystemOrderingPoint"),
        "unexpected error: {error}"
    );
}

/// The release of an entity wakes a close that waits for its ordering point, and nothing consumes
/// the ordering point any more.
#[test]
#[test_r::timeout("30s")]
async fn releasing_an_entity_wakes_the_close_that_waits_for_its_ordering_point() {
    let rs = replay_of_an_entity_ordering_point(end_for(4, 42)).await;
    let anchor = start_open_invocation(&rs).await;
    read_open_anchor_terminal(&rs, replayed_invocation_id())
        .await
        .unwrap()
        .unwrap();
    let (body, mut reconstruction) = claim_replaying_body(&rs, 2).await;
    reconstruction.body_settled();
    rs.await_resolution(body).await.unwrap();

    let invocation_id = replayed_invocation_id();
    let mut close = Box::pin(rs.close_invocation_anchor(anchor, &invocation_id));
    assert_pending(&mut close, "closing the anchor behind the ordering point").await;
    drop(reconstruction);
    let error = tokio::time::timeout(Duration::from_secs(2), close)
        .await
        .expect("the release of the entity must wake the close")
        .expect_err("an ordering point nothing consumes is a divergence");
    assert!(
        error.to_string().contains("FilesystemOrderingPoint"),
        "unexpected error: {error}"
    );
}

/// A nested tool removes its private directories after its body settled and its terminal was
/// consumed, while the outer body still waits for its own terminal. The ordering point at the
/// head is not a record the outer body left behind.
#[test]
#[test_r::timeout("30s")]
async fn the_ordering_point_of_a_held_nested_entity_is_not_an_unconsumed_scope_entry() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(2)),
        rejected_tool_reconstruction_start(OplogIndex::from_u64(3)),
        end_for(4, 42),
        ordering_point(4, 0),
        end_for(3, 1),
        invocation_finished(),
    ])
    .await;
    start_open_invocation(&rs).await;
    let (_outer, mut outer_reconstruction) = claim_replaying_body(&rs, 2).await;
    let (nested, mut nested_reconstruction) = claim_replaying_body(&rs, 3).await;
    nested_reconstruction.body_settled();
    rs.await_resolution(nested).await.unwrap();
    outer_reconstruction.body_settled();

    let outer = OplogIndex::from_u64(3);
    let unconsumed = async || {
        rs.unconsumed_scope_head(
            outer,
            rs.historical_reconstruction_bodies().borrow().clone(),
        )
        .await
        .unwrap()
    };
    assert_eq!(unconsumed().await, None);
    drop(nested_reconstruction);
    assert_eq!(unconsumed().await, Some(OplogIndex::from_u64(6)));
}

#[test]
#[test_r::timeout("10s")]
async fn a_filesystem_ordering_point_of_an_abandoned_operation_is_inert() {
    // The operation at 2 lies in a deleted region; its surviving marker replays nothing and
    // does not hold the positional entry after it.
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        OplogEntry::RecoverySucceeded {
            timestamp: Timestamp::now_utc(),
        },
        start_now(),
        ordering_point(2, 0),
        remove_retry_policy(),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let rs = test_replay_state(
        test_agent_id(),
        oplog as Arc<dyn Oplog>,
        DeletedRegions::from_regions([OplogRegion::from_range(2..=2)]),
        None,
    )
    .await
    .unwrap();

    let (index, entry) = rs.get_oplog_entry(None).await.unwrap();
    assert_eq!(index, OplogIndex::from_u64(4));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
}

#[test]
#[test_r::timeout("30s")]
async fn quota_credit_follows_retained_end_order_before_and_after_materialization() {
    use crate::durable_host::quota::types::QuotaTokenEntry;
    use golem_common::model::oplog::payload::{
        HostRequestQuotaReserveRequest, HostResponseQuotaReserveResult, QuotaTokenId,
    };
    use golem_common::model::quota::{Reservation, ReserveResult, ResourceName};

    for late in [false, true] {
        let id = QuotaTokenId::CreatedAt(OplogIndex::from_u64(91));
        let start = |amount| OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::GolemQuotaTokenReserve,
            invocation_id: None,
            observational_owner: None,
            request: Some(OplogPayload::Inline(Box::new(
                HostRequest::QuotaReserveRequest(HostRequestQuotaReserveRequest {
                    token: Some(id),
                    amount,
                }),
            ))),
            durable_function_type: DurableFunctionType::WriteRemote,
            span_started: None,
            denial: None,
            creation_record: None,
            tool_contract: None,
        };
        let end = |start_index, credit_after, seconds| OplogEntry::End {
            timestamp: Timestamp::now_utc(),
            start_index: OplogIndex::from_u64(start_index),
            response: Some(OplogPayload::Inline(Box::new(
                HostResponse::QuotaReserveResult(HostResponseQuotaReserveResult {
                    result: ReserveResult::Ok(Reservation::Unlimited),
                    credit_after,
                    credit_at_seconds: seconds,
                    credit_at_nanos: 0,
                }),
            ))),
            forced_commit: false,
            span_finished: None,
            span_attributes: None,
            tool_contract: None,
        };
        let rs = replay_state_over(vec![
            OplogEntry::RecoverySucceeded {
                timestamp: Timestamp::now_utc(),
            },
            start_now(),
            start(3),
            start(5),
            end(4, 29, 9),
            end(3, 7, 8),
            end_for(2, 42),
        ])
        .await;
        let token = Arc::new(std::sync::Mutex::new(QuotaTokenEntry::pending(
            EnvironmentId::new(),
            ResourceName("calls".into()),
            71,
            0,
            jiff::Timestamp::UNIX_EPOCH,
        )));
        if !late {
            rs.register_quota_token(id, &token).unwrap();
        }
        let clock = rs
            .claim_concurrent_start(
                &HostFunctionName::MonotonicClockNow,
                &DurableFunctionType::ReadLocal,
            )
            .await
            .unwrap();
        rs.await_resolution(clock).await.unwrap();
        if late {
            rs.register_quota_token(id, &token).unwrap();
        }
        assert_eq!(token.lock().unwrap().last_credit(), 7);
        assert_eq!(
            *token.lock().unwrap().last_credit_at(),
            jiff::Timestamp::from_second(8).unwrap()
        );
        for _ in 0..2 {
            let reserve = rs
                .claim_concurrent_start(
                    &HostFunctionName::GolemQuotaTokenReserve,
                    &DurableFunctionType::WriteRemote,
                )
                .await
                .unwrap();
            rs.await_resolution(reserve).await.unwrap();
            assert_eq!(
                token.lock().unwrap().last_credit(),
                7,
                "late adoption must not apply the End twice"
            );
        }
    }
}

fn cancel_delivered(
    invocation_id: golem_common::model::InvocationId,
    entity_parent_start_index: Option<u64>,
) -> OplogEntry {
    OplogEntry::InvocationCancelDelivered {
        timestamp: Timestamp::now_utc(),
        invocation_id,
        entity_parent_start_index: entity_parent_start_index.map(OplogIndex::from_u64),
    }
}

#[test]
#[test_r::timeout("30s")]
async fn a_cancel_delivery_marker_of_an_open_invocation_is_not_taken_by_a_positional_reader() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        cancel_delivered(replayed_invocation_id(), None),
        remove_retry_policy(),
    ])
    .await;
    start_open_invocation(&rs).await;
    let mut positional = Box::pin(rs.get_oplog_entry(None));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut positional)
            .await
            .is_err(),
        "the cancel delivery marker of an open invocation is reserved for its delivery"
    );
}

#[test]
#[test_r::timeout("30s")]
async fn a_cancel_delivery_marker_of_an_invocation_that_is_not_open_is_skipped() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        cancel_delivered(other_invocation_id(), None),
        remove_retry_policy(),
    ])
    .await;
    let (index, entry) = tokio::time::timeout(Duration::from_secs(2), rs.get_oplog_entry(None))
        .await
        .expect("an inert marker does not hold the cursor")
        .unwrap();
    assert_eq!(index, OplogIndex::from_u64(3));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
}

#[test]
#[test_r::timeout("30s")]
async fn a_claim_with_an_invocation_id_does_not_pass_a_cancel_delivery_marker() {
    // The recorded guest received the cancel request at 4, before it made the call at 5, so
    // that call's Start cannot be claimed ahead of the delivery while the call at 3 holds the
    // head.
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        anchored_start(2, 0),
        cancel_delivered(replayed_invocation_id(), None),
        anchored_start(2, 1),
        end_for(5, 42),
    ])
    .await;
    start_open_invocation(&rs).await;
    let mut claim = std::pin::pin!(rs.claim_start_or_replay_end(anchored_claim(2, 1)));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), claim.as_mut())
            .await
            .is_err(),
        "the claim waits for the cancel delivery recorded before its Start"
    );
}

#[test]
#[test_r::timeout("30s")]
async fn a_recorded_cancel_delivery_holds_the_cursor_until_the_guest_receives_it() {
    let rs = replay_state_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        cancel_delivered(replayed_invocation_id(), None),
        remove_retry_policy(),
    ])
    .await;
    start_open_invocation(&rs).await;
    assert_eq!(
        rs.cancel_delivery_marker(replayed_invocation_id(), Some(OplogIndex::from_u64(2))),
        None,
        "a body Store has no marker of its own"
    );
    let marker = rs
        .cancel_delivery_marker(replayed_invocation_id(), None)
        .expect("the primary Store's marker is scanned");
    assert_eq!(marker, OplogIndex::from_u64(3));
    let barrier = rs
        .await_cancel_delivery(replayed_invocation_id(), None, marker)
        .await
        .unwrap();
    let mut positional = Box::pin(rs.get_oplog_entry(None));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut positional)
            .await
            .is_err(),
        "no later entry replays before the guest received the request"
    );
    barrier.acknowledge();
    let (index, entry) = tokio::time::timeout(Duration::from_secs(2), positional)
        .await
        .expect("the acknowledged delivery releases the cursor")
        .unwrap();
    assert_eq!(index, OplogIndex::from_u64(4));
    assert!(matches!(entry, OplogEntry::RemoveRetryPolicy { .. }));
}

#[test]
#[test_r::timeout("30s")]
async fn a_live_cancel_delivery_marker_survives_a_shrink_and_regrow_of_the_replay_target() {
    let (rs, oplog) = replay_state_and_oplog_over(vec![
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
    ])
    .await;
    let marker = oplog
        .add(cancel_delivered(replayed_invocation_id(), None))
        .await
        .unwrap();
    rs.record_cancel_delivery(replayed_invocation_id(), None, marker);

    // Growing over the marker this Store recorded live finds it at the same index.
    rs.set_replay_target(marker).await.unwrap();
    assert_eq!(
        rs.cancel_delivery_marker(replayed_invocation_id(), None),
        Some(marker)
    );
    rs.set_replay_target(OplogIndex::from_u64(2)).await.unwrap();
    assert_eq!(
        rs.cancel_delivery_marker(replayed_invocation_id(), None),
        None,
        "a marker beyond the target is hidden"
    );
    rs.set_replay_target(marker).await.unwrap();
    assert_eq!(
        rs.cancel_delivery_marker(replayed_invocation_id(), None),
        Some(marker)
    );

    // A marker of the same delivery at another index is oplog corruption.
    rs.set_replay_target(OplogIndex::from_u64(2)).await.unwrap();
    rs.record_cancel_delivery(replayed_invocation_id(), None, OplogIndex::from_u64(9));
    assert!(rs.set_replay_target(marker).await.is_err());
}

#[test]
#[test_r::timeout("30s")]
async fn two_cancel_delivery_markers_for_one_store_are_oplog_corruption() {
    let oplog = Arc::new(InMemoryOplog::new());
    for entry in [
        OplogEntry::recovery_succeeded(),
        unpinned_invocation_started(),
        cancel_delivered(replayed_invocation_id(), None),
        cancel_delivered(replayed_invocation_id(), Some(9)),
        cancel_delivered(replayed_invocation_id(), None),
    ] {
        oplog.add(entry).await.unwrap();
    }
    let error = test_replay_state(
        test_agent_id(),
        oplog as Arc<dyn Oplog>,
        DeletedRegions::default(),
        None,
    )
    .await
    .expect_err("a second marker for the same invocation and Store is rejected");
    assert!(
        error.to_string().contains("is delivered at 3 and at 5"),
        "unexpected error: {error}"
    );
}

/// A result recorded at the export's return awaits its settlement, so a cancel request can still
/// reach the background work after it. Any other terminal settles the invocation.
#[test]
async fn a_terminal_settles_its_invocation_unless_it_awaits_the_settlement() {
    let finished = |awaits| {
        let mut entry = invocation_finished();
        if let OplogEntry::AgentInvocationFinished {
            awaits_settlement, ..
        } = &mut entry
        {
            *awaits_settlement = awaits;
        }
        entry
    };
    let settled = invocation_settled_for(replayed_invocation_id());
    for (history, settles) in [
        (vec![], false),
        (vec![finished(false)], true),
        (vec![finished(true)], false),
        (vec![finished(true), settled], true),
    ] {
        let mut entries = vec![
            OplogEntry::recovery_succeeded(),
            unpinned_invocation_started(),
        ];
        entries.extend(history);
        let rs = replay_state_over(entries).await;
        assert_eq!(rs.settles_in_history(replayed_invocation_id()), settles);
        assert!(!rs.settles_in_history(other_invocation_id()));
    }
}
