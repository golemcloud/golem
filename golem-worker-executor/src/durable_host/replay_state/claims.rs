use super::*;
use crate::durable_host::tool::operation::OwnerToolOperation;
use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};
use golem_common::model::AgentId;
use golem_common::model::oplog::payload::types::SerializableToolAdmissionRefusal;

pub(super) type AdmissionRefusal = (OwnerToolOperation, String);

/// Whether `claim` is the claim of the recorded admission refusal of `admission`. A recorded claim
/// that does not decode is a read error of `owner` at the terminal that holds the refusal.
pub(super) fn matching_admission_refusal(
    owner: &AgentId,
    admission: Option<&AdmissionRefusal>,
    claim: &StartClaim,
) -> Result<Option<(SerializableToolAdmissionRefusal, OplogIndex)>, WorkerExecutorError> {
    let Some((operation, initiating_function)) = admission else {
        return Ok(None);
    };
    let Some((expected, terminal_index)) = operation.expected_admission_refusal() else {
        return Ok(None);
    };
    let matches = match &expected {
        SerializableToolAdmissionRefusal::BeforeStart {
            initiating_function: function,
            claim: encoded,
        } => {
            function == initiating_function
                && desert_rust::deserialize::<StartClaim>(encoded).map_err(|_| {
                    WorkerExecutorError::from(UnreadableOplog::new(
                        owner,
                        OplogReadError::corruption(
                            OplogReadSource::Other("tool admission refusal"),
                            format!(
                                "failed to decode the recorded admission claim at oplog index {terminal_index}"
                            ),
                        ),
                    ))
                })? == claim.recorded_identity()
        }
        SerializableToolAdmissionRefusal::AtRecordedOplogEntry { .. }
        | SerializableToolAdmissionRefusal::BeforePositional { .. }
        | SerializableToolAdmissionRefusal::BeforeInputRead { .. }
        | SerializableToolAdmissionRefusal::BeforeDurableInputDisposal { .. }
        | SerializableToolAdmissionRefusal::BeforeAttachmentDisposal { .. } => false,
    };
    Ok(
        (matches || operation.observed_admission_refusal().is_some())
            .then_some((expected, terminal_index)),
    )
}

/// Whether a claimed `Start` records a durable call or opens a durable scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, desert_rust::BinaryCodec)]
pub(crate) enum StartKind {
    /// A durable call `Start`, which carries a request.
    Call,
    /// A durable scope `Start`, which carries no request.
    Scope,
}

/// Whether a call makes host-internal calls under its own `Start` (see
/// `DurableCallSession::invoke_host_internal_access`), and when replay claims them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum HostInternalCalls {
    /// The call makes none.
    #[default]
    None,
    /// The call claims them before it resolves. A guest read recorded after them waits for them.
    ClaimedBeforeResolution,
    /// The call claims them only after it resolves. A guest read recorded while the call is open
    /// must not wait for them: the terminal of the call can lie only behind that read.
    ClaimedAfterResolution,
}

impl HostInternalCalls {
    pub(crate) fn are_made(self) -> bool {
        self != Self::None
    }
}

/// Typed descriptor of the recorded `Start` entry a replay claim is looking for. Every claim is
/// driven through the single core [`CursorTx::claim_start`].
///
/// A `Start` is identified by the invocation id of the guest call that recorded it (see
/// [`DurableInvocationId`]) together with its function name and kind. One guest call can record
/// several `Start`s with the same function name, such as the retries of one request or the chunks
/// of one stream; they are recorded one after another, so they are claimed in oplog order. The
/// durable function type, the parent `Start` and the observational owner must match as well.
#[derive(Debug, Clone, PartialEq, desert_rust::BinaryCodec)]
pub(crate) struct StartClaim {
    function_name: HostFunctionName,
    /// The function of the `Start` a tool invocation records when it rejects the call before
    /// dispatch. The claim takes either kind of `Start`, whichever the call recorded.
    tool_rejection_function_name: Option<HostFunctionName>,
    function_type: DurableFunctionType,
    kind: StartKind,
    parent_start_index: Option<OplogIndex>,
    observational_owner: Option<OplogIndex>,
    invocation_id: Option<DurableInvocationId>,
    /// The `Start` opens a custom durable invocation. Replay returns its persisted result without
    /// executing its body, so the records under it are drained instead of claimed.
    custom_invocation: bool,
    /// The call makes host-internal calls under its own `Start` (see
    /// `DurableCallSession::invoke_host_internal_access`). When its recorded terminal is a
    /// `Cancelled` without a partial result, the guest never observed the call, and the records
    /// of those host-internal calls are drained instead of claimed.
    host_internal_calls: bool,
    /// Replay policy, not recorded admission identity: the call claims its host-internal calls
    /// only after it resolves.
    #[transient(false)]
    resolves_before_host_internal_calls: bool,
    /// Replay policy, not recorded admission identity: a completed tool abandoned this
    /// guest call at return, so its host-internal records need no reconstruction.
    #[transient(false)]
    abandon_incomplete_host_internal_calls: bool,
}

impl StartClaim {
    /// A durable call `Start` with no parent record.
    pub(crate) fn unowned(
        function_name: &HostFunctionName,
        function_type: &DurableFunctionType,
    ) -> Self {
        Self {
            function_name: function_name.clone(),
            tool_rejection_function_name: None,
            function_type: function_type.clone(),
            kind: StartKind::Call,
            parent_start_index: None,
            observational_owner: None,
            invocation_id: None,
            custom_invocation: false,
            host_internal_calls: false,
            resolves_before_host_internal_calls: false,
            abandon_incomplete_host_internal_calls: false,
        }
    }

    /// A durable call `Start` owned by another durable record (`parent_start_index` points at the
    /// owning scope, call or entity invocation `Start`).
    pub(crate) fn owned(
        function_name: &HostFunctionName,
        function_type: &DurableFunctionType,
        parent_start_index: OplogIndex,
    ) -> Self {
        Self {
            parent_start_index: Some(parent_start_index),
            ..Self::unowned(function_name, function_type)
        }
    }

    /// The `Start` of a tool invocation under its owner: either the accepted entity invocation
    /// `Start` or the `Start` of the rejection recorded before dispatch.
    pub(crate) fn tool_invocation(
        accepted_function_name: &HostFunctionName,
        rejected_function_name: &HostFunctionName,
        function_type: &DurableFunctionType,
        parent_start_index: OplogIndex,
    ) -> Self {
        Self {
            tool_rejection_function_name: Some(rejected_function_name.clone()),
            ..Self::owned(accepted_function_name, function_type, parent_start_index)
        }
    }

    /// A durable scope `Start`: request-less and optionally owned by an entity invocation.
    /// Primary scopes remain unowned; entity scope Starts point at the entity invocation Start.
    pub(crate) fn scope(
        function_name: &HostFunctionName,
        function_type: &DurableFunctionType,
        parent_start_index: Option<OplogIndex>,
    ) -> Self {
        Self {
            kind: StartKind::Scope,
            parent_start_index,
            ..Self::unowned(function_name, function_type)
        }
    }

    /// The `Start` of a custom durable invocation with `invocation_id`.
    pub(crate) fn custom_invocation(
        function_name: &HostFunctionName,
        function_type: &DurableFunctionType,
        parent_start_index: Option<OplogIndex>,
        invocation_id: DurableInvocationId,
    ) -> Self {
        Self {
            parent_start_index,
            invocation_id: Some(invocation_id),
            custom_invocation: true,
            ..Self::unowned(function_name, function_type)
        }
    }

    pub(crate) fn with_observational_owner(
        mut self,
        observational_owner: Option<OplogIndex>,
    ) -> Self {
        self.observational_owner = observational_owner;
        self
    }

    /// Requires the recorded `Start` to carry `invocation_id`, the invocation id of the guest call
    /// that is claiming it.
    pub(crate) fn with_invocation_id(mut self, invocation_id: Option<DurableInvocationId>) -> Self {
        self.invocation_id = invocation_id;
        self
    }

    /// Sets whether the call makes host-internal calls, which is part of its recorded identity,
    /// and when replay claims them, which is not.
    pub(crate) fn with_host_internal_calls(mut self, calls: HostInternalCalls) -> Self {
        self.host_internal_calls = calls.are_made();
        self.resolves_before_host_internal_calls =
            calls == HostInternalCalls::ClaimedAfterResolution;
        self
    }

    /// The claim without its replay policy, as an admission refusal records it.
    fn recorded_identity(&self) -> Self {
        Self {
            resolves_before_host_internal_calls: false,
            abandon_incomplete_host_internal_calls: false,
            ..self.clone()
        }
    }

    pub(super) fn makes_host_internal_calls(&self) -> bool {
        self.host_internal_calls
    }

    pub(super) fn resolves_before_host_internal_calls(&self) -> bool {
        self.resolves_before_host_internal_calls
    }

    pub(crate) fn with_abandoned_host_internal_calls(mut self, abandoned: bool) -> Self {
        self.abandon_incomplete_host_internal_calls = abandoned;
        self
    }

    pub(super) fn abandons_incomplete_host_internal_calls(&self) -> bool {
        self.abandon_incomplete_host_internal_calls
    }

    pub(super) fn matches_function_name(&self, actual: &HostFunctionName) -> bool {
        *actual == self.function_name || self.tool_rejection_function_name.as_ref() == Some(actual)
    }

    /// Whether the `Start` must carry a request payload: `true` for durable host calls, `false`
    /// for durable-scope `Start`s.
    pub(super) fn carries_request(&self) -> bool {
        self.kind == StartKind::Call
    }

    /// The expected recorded `parent_start_index`.
    pub(super) fn expected_parent_start_index(&self) -> Option<OplogIndex> {
        self.parent_start_index
    }

    /// Whether the claimed `Start` is an entity invocation, whose replayed body is a historical
    /// reconstruction.
    pub(super) fn is_reconstruction_claim(&self) -> bool {
        self.function_name == HostFunctionName::GolemEntityInvoke
    }

    pub(super) fn is_custom_invocation(&self) -> bool {
        self.custom_invocation
    }

    pub(super) fn expected_invocation_id(&self) -> Option<DurableInvocationId> {
        self.invocation_id
    }

    pub(super) fn matches_start_identity(&self, entry: &OplogEntry) -> bool {
        RecordedStart::of(entry).is_some_and(|recorded| self.matches_recorded(&recorded))
    }

    pub(super) fn matches_recorded(&self, recorded: &RecordedStart) -> bool {
        self.identities().any(|identity| identity == *recorded)
    }

    fn identities(&self) -> impl Iterator<Item = RecordedStart> {
        std::iter::once(&self.function_name)
            .chain(&self.tool_rejection_function_name)
            .map(|name| RecordedStart {
                function_name: name.clone(),
                function_type: self.function_type.clone(),
                parent_start_index: self.parent_start_index,
                observational_owner: self.observational_owner,
                invocation_id: self.invocation_id,
                carries_request: self.carries_request(),
            })
    }

    /// The host call that the claim stands for, without its request.
    pub(crate) fn replay_host_call(&self) -> ReplayHostCall {
        ReplayHostCall {
            function_name: self.function_name.to_string(),
            durable_function_type: self.function_type.clone().into(),
            parent_start_index: self.parent_start_index,
            invocation_id: self.invocation_id,
            observational_owner: self.observational_owner,
            carries_request: self.carries_request(),
            request: None,
        }
    }

    /// The divergence of the call that the claim stands for from the recorded `Start` at
    /// `index`.
    pub(super) fn divergence_from_start(
        &self,
        index: OplogIndex,
        recorded: &RecordedStart,
    ) -> ReplayDivergence {
        let expected = recorded.replay_host_call();
        let actual = self.replay_host_call();
        let mut mismatched = expected.mismatched_fields(&actual);
        if self.matches_function_name(&recorded.function_name) {
            mismatched.retain(|field| *field != StartIdentityField::FunctionName);
        }
        ReplayDivergence {
            oplog_index: index,
            expected: ReplayStep::HostCall(expected),
            actual: ReplayStep::HostCall(actual),
            mismatched,
            replay_start: None,
        }
    }

    /// The divergence of the call that the claim stands for from its matching `Start` at
    /// `index`, which lies in a deleted replay region.
    pub(crate) fn divergence_in_deleted_region(&self, index: OplogIndex) -> ReplayDivergence {
        ReplayDivergence {
            oplog_index: index,
            expected: ReplayStep::described("a matching Start in a deleted replay region"),
            actual: ReplayStep::HostCall(self.replay_host_call()),
            mismatched: Vec::new(),
            replay_start: None,
        }
    }

    /// The divergence of the call that the claim stands for from the recorded `entry` at
    /// `index`, or from the end of the recorded history at `index` when there is no entry.
    pub(crate) fn divergence_at(
        &self,
        index: OplogIndex,
        entry: Option<&OplogEntry>,
    ) -> ReplayDivergence {
        match entry.and_then(RecordedStart::of) {
            Some(recorded) => self.divergence_from_start(index, &recorded),
            None => ReplayDivergence {
                oplog_index: index,
                expected: entry.map_or_else(ReplayStep::end_of_history, recorded_step),
                actual: ReplayStep::HostCall(self.replay_host_call()),
                mismatched: Vec::new(),
                replay_start: None,
            },
        }
    }

    /// Human-readable description of the expected `Start`, used as the "expected" side of an
    /// `unexpected_oplog_entry` claim error.
    pub(crate) fn expected_description(&self) -> String {
        let function_name = match &self.tool_rejection_function_name {
            Some(rejected) => format!("{} or {rejected}", self.function_name),
            None => self.function_name.to_string(),
        };
        let request = match self.kind {
            StartKind::Call => "Some(..)",
            StartKind::Scope => "None",
        };
        let description = format!(
            "Start {{ {function_name}, {:?}, request: {request}, parent_start_index: {:?} }}",
            self.function_type, self.parent_start_index
        );
        match self.invocation_id {
            Some(invocation_id) => format!("{description} with invocation id {invocation_id}"),
            None => description,
        }
    }
}

/// The identity of a recorded `Start` entry: the fields a [`StartClaim`] matches.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RecordedStart {
    pub(super) function_name: HostFunctionName,
    function_type: DurableFunctionType,
    parent_start_index: Option<OplogIndex>,
    observational_owner: Option<OplogIndex>,
    invocation_id: Option<DurableInvocationId>,
    carries_request: bool,
}

/// Positions move from the ahead index to the retained index or leave both on claim.
#[derive(Debug, Default)]
pub struct Candidates {
    identities: HashMap<RecordedStart, std::collections::BTreeSet<OplogIndex>>,
    calls: HashMap<DurableInvocationId, std::collections::BTreeSet<OplogIndex>>,
}

impl Candidates {
    pub fn insert(&mut self, index: OplogIndex, start: RecordedStart) {
        if let Some(id) = start.invocation_id {
            self.calls.entry(id).or_default().insert(index);
        }
        self.identities.entry(start).or_default().insert(index);
    }

    pub fn remove(&mut self, index: OplogIndex, start: &RecordedStart) {
        if let Some(id) = start.invocation_id
            && let Some(set) = self.calls.get_mut(&id)
        {
            set.remove(&index);
            if set.is_empty() {
                self.calls.remove(&id);
            }
        }
        if let Some(set) = self.identities.get_mut(start) {
            set.remove(&index);
            if set.is_empty() {
                self.identities.remove(start);
            }
        }
    }

    pub fn first(&self, claim: &StartClaim, from: OplogIndex) -> Option<OplogIndex> {
        claim
            .identities()
            .filter_map(|key| self.identities.get(&key)?.range(from..).next().copied())
            .min()
    }

    pub fn latest(&self, claim: &StartClaim) -> Option<OplogIndex> {
        claim
            .identities()
            .filter_map(|key| self.identities.get(&key)?.last().copied())
            .max()
    }

    pub fn first_of(&self, id: DurableInvocationId, from: OplogIndex) -> Option<OplogIndex> {
        self.calls.get(&id)?.range(from..).next().copied()
    }
}

impl RecordedStart {
    pub fn invocation_id(&self) -> Option<DurableInvocationId> {
        self.invocation_id
    }

    pub(super) fn replay_host_call(&self) -> ReplayHostCall {
        ReplayHostCall {
            function_name: self.function_name.to_string(),
            durable_function_type: self.function_type.clone().into(),
            parent_start_index: self.parent_start_index,
            invocation_id: self.invocation_id,
            observational_owner: self.observational_owner,
            carries_request: self.carries_request,
            request: None,
        }
    }

    pub(super) fn of(entry: &OplogEntry) -> Option<Self> {
        match entry {
            OplogEntry::Start {
                function_name,
                invocation_id,
                observational_owner,
                request,
                durable_function_type,
                parent_start_index,
                ..
            } => Some(Self {
                function_name: function_name.clone(),
                function_type: durable_function_type.clone(),
                parent_start_index: *parent_start_index,
                observational_owner: *observational_owner,
                invocation_id: *invocation_id,
                carries_request: request.is_some(),
            }),
            _ => None,
        }
    }
}

pub(crate) enum ReplayStartClaimOutcome {
    Claimed {
        handle: ReplayCallHandle,
        entry: Box<OplogEntry>,
    },
    ReplayEnded,
    /// The matching `Start` at `start_index` belongs to a deleted replay region.
    DeletedRegion {
        start_index: OplogIndex,
    },
    /// No matching `Start` remains, but the issuing Store already continued live locally (an
    /// incomplete entity past a deleted region or a replay target that grew after it went live)
    /// while the shared cursor still replays other owners' records. The call is a new live call of
    /// that Store; its local live continuation is idempotent to re-enter.
    StoreAlreadyLive,
}

impl ReplayState {
    /// Retires a claimed incomplete call without recording cancellation or advancing replay.
    pub(crate) async fn retire_incomplete_admission_claim(
        &self,
        start_index: OplogIndex,
    ) -> Result<bool, WorkerExecutorError> {
        self.run_owned_cursor_op(move |state| async move {
            if state.has_visible_terminal(start_index).await? {
                return Ok(false);
            }
            let mut st = state.cursor.state.lock().await;
            if st.skipped_regions.is_in_deleted_region(start_index)
                || !st.starts.has_claim(start_index)
            {
                return Err(WorkerExecutorError::unexpected_oplog_entry(
                    start_index,
                    "claimed incomplete admission Start",
                    format!("Start {start_index} is deleted or has no pending resolver"),
                ));
            }
            st.starts.unregister_incomplete(start_index);
            drop(st);
            state.cursor.progress.notify_waiters();
            Ok(true)
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn has_unclaimed_start_before(
        &self,
        claim: StartClaim,
        terminal_index: OplogIndex,
    ) -> Result<bool, WorkerExecutorError> {
        self.run_owned_cursor_op(move |state| async move {
            state
                .cursor
                .state
                .lock()
                .await
                .has_unclaimed_start_before(&state.cursor, &claim, terminal_index)
                .await
        })
        .await
    }

    /// Waits until a blocked claim may run again.
    ///
    /// Only a running Store of the owner moves the cursor, changes the active bodies or selects
    /// an owner failure. When the owner's tasks are stopped (executor shutdown or deletion), no
    /// such Store remains, so the wait ends there instead of keeping the owner's retirement
    /// pending forever.
    pub(super) async fn wait_while_blocked(
        &self,
        blocked: BlockedOn,
        progress: std::pin::Pin<&mut tokio::sync::futures::Notified<'_>>,
    ) -> Result<(), WorkerExecutorError> {
        #[cfg(test)]
        if matches!(
            blocked,
            BlockedOn::ActiveBody(_) | BlockedOn::Reconstruction { .. }
        ) {
            self.cursor
                .active_body_waits
                .send_modify(|waits| *waits += 1);
        }
        self.unless_owner_ended(async {
            blocked.wait(progress).await;
            Ok(())
        })
        .await
    }

    /// Runs `wait`, and gives an error instead when the owner fails or its tasks stop first: the
    /// cursor does not move any more then, so a wait for it would never end.
    pub(in crate::durable_host) async fn unless_owner_ended<T>(
        &self,
        wait: impl Future<Output = Result<T, WorkerExecutorError>>,
    ) -> Result<T, WorkerExecutorError> {
        let owner_tasks_stopped = async {
            match self.cursor.oplog.task_owner() {
                Some(tasks) => tasks.stopped().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            failure = self.cursor.owner_tool_operations.wait_for_owner_failure() => {
                Err(super::cursor::historical_reconstruction_owner_failure(failure))
            }
            () = owner_tasks_stopped => Err(WorkerExecutorError::Interrupted {
                kind: golem_common::model::InterruptKind::Jump,
            }),
            result = wait => result,
        }
    }

    /// Runs a [`StartClaim`] as an owned cursor operation: acquire a cursor transaction, claim
    /// the described `Start` (consuming it and registering a resolver receiver atomically), and
    /// return the registered handle together with the claimed entry. Shared frame of every
    /// public claim wrapper below.
    #[cfg(test)]
    async fn claim_start(
        &self,
        claim: StartClaim,
    ) -> Result<(ReplayCallHandle, Box<OplogEntry>), WorkerExecutorError> {
        match self.claim_start_or_replay_end(claim.clone()).await? {
            ReplayStartClaimOutcome::Claimed { handle, entry } => Ok((handle, entry)),
            ReplayStartClaimOutcome::ReplayEnded => Err(WorkerExecutorError::replay_divergence(
                claim.divergence_at(self.last_replayed_index().next(), None),
            )),
            ReplayStartClaimOutcome::DeletedRegion { start_index } => {
                Err(WorkerExecutorError::replay_divergence(
                    claim.divergence_in_deleted_region(start_index),
                ))
            }
            ReplayStartClaimOutcome::StoreAlreadyLive => {
                unreachable!("strict claims are never issued on behalf of a live Store")
            }
        }
    }

    /// Claims a recorded `Start`, reports that the same cursor transaction observed replay already
    /// ended, or identifies a matching `Start` removed by a replay jump. A missing match while an
    /// active entity body owns the cursor head waits for that body or for cursor progress (see
    /// [`CursorTx::active_body_owning_head`]); any other missing match is decided by
    /// [`CursorTx::decide_missing_start`].
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) async fn claim_start_or_replay_end(
        &self,
        claim: StartClaim,
    ) -> Result<ReplayStartClaimOutcome, WorkerExecutorError> {
        self.claim_start_for_store_observed(claim, false, |_, _| {})
            .await
    }

    /// [`Self::claim_start_or_replay_end`] issued on behalf of a Store whose own liveness is
    /// `store_live`. Replay admission of a Store that already continued live locally still claims
    /// while unclaimed retained `Start`s exist, so that a late owner adopts its recorded `Start`
    /// instead of appending a duplicate; when no `Start` matches before the replay target, the
    /// call is reported as [`ReplayStartClaimOutcome::StoreAlreadyLive`] rather than divergence.
    pub(crate) async fn claim_start_for_store(
        &self,
        claim: StartClaim,
        store_live: bool,
    ) -> Result<ReplayStartClaimOutcome, WorkerExecutorError> {
        self.claim_start_for_store_observed(claim, store_live, |_, _| {})
            .await
    }

    /// Shared claim loop of the wrappers above: claims on behalf of a Store whose own liveness is
    /// `store_live` and notifies `on_claim` of every accepted claim inside the owned cursor
    /// operation.
    pub(crate) async fn claim_start_for_store_observed(
        &self,
        claim: StartClaim,
        store_live: bool,
        on_claim: impl Fn(OplogIndex, &OplogEntry) + Clone + Send + Sync + 'static,
    ) -> Result<ReplayStartClaimOutcome, WorkerExecutorError> {
        self.claim_start_for_store_with_admission(claim, store_live, on_claim, None)
            .await
    }

    pub(crate) async fn claim_start_for_store_with_admission(
        &self,
        claim: StartClaim,
        store_live: bool,
        on_claim: impl Fn(OplogIndex, &OplogEntry) + Clone + Send + Sync + 'static,
        admission: Option<AdmissionRefusal>,
    ) -> Result<ReplayStartClaimOutcome, WorkerExecutorError> {
        self.claim_start_for_store_with_observation(claim, store_live, on_claim, admission, false)
            .await
    }

    /// An observation records nothing until its input is ready, so its Start may follow
    /// other guest calls or remain absent at the replay tail.
    pub(crate) async fn claim_start_for_store_with_observation(
        &self,
        claim: StartClaim,
        store_live: bool,
        on_claim: impl Fn(OplogIndex, &OplogEntry) + Clone + Send + Sync + 'static,
        admission: Option<AdmissionRefusal>,
        deferred_observation: bool,
    ) -> Result<ReplayStartClaimOutcome, WorkerExecutorError> {
        enum Decision {
            Load(OplogIndex, u64),
            ReplayEnded,
            DeletedRegion(OplogIndex),
            StoreAlreadyLive,
        }
        let mut selected = None;
        loop {
            let progress = self.cursor.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();

            let owned_claim = claim.clone();
            let on_claim = on_claim.clone();
            let admission = admission.clone();
            let mut loaded = selected.take();
            let (claimed, blocked, missing) = self
                .run_owned_cursor_op(move |state| async move {
                    let gated = async |tx: &mut super::cursor::CursorTx<'_>| {
                        match tx.claim_start(&owned_claim, &mut loaded).await {
                            Ok(StartClaimAttempt::Load(index, revision)) => {
                                Ok((None, None, Some(Decision::Load(index, revision))))
                            }
                            Ok(StartClaimAttempt::Claimed(handle, entry)) => {
                                on_claim(handle.start_idx(), &entry);
                                Ok((Some((handle, entry)), None, None))
                            }
                            Ok(StartClaimAttempt::Blocked(on)) => Ok((None, Some(on), None)),
                            Ok(StartClaimAttempt::Missing) => {
                                // Draining the cursor can retain calls the guest has not
                                // reproduced. Exhaustion does not permit changing their identity.
                                if let Some(invocation_id) = owned_claim.expected_invocation_id()
                                    && let Some((index, recorded)) =
                                        tx.unclaimed_start_with_invocation_id(invocation_id)
                                {
                                    return Err(WorkerExecutorError::replay_divergence(
                                        owned_claim.divergence_from_start(index, &recorded),
                                    ));
                                }
                                // Every record of an entity body precedes its recorded
                                // `Cancelled`. A replaying body that claims beyond them would
                                // issue the call after its recorded cancellation point, so the
                                // claim waits until the body is aborted, which drops it.
                                if let Some(body) = tx
                                    .st
                                    .claim_nearest_body(
                                        owned_claim.expected_parent_start_index(),
                                        owned_claim.expected_invocation_id(),
                                    )
                                    .filter(|body| tx.st.owners.is_cancelled_entity(*body))
                                {
                                    let mut bodies =
                                        tx.cursor.reconstruction_claims.subscribe_bodies();
                                    if bodies.borrow_and_update().contains(&body) {
                                        return Ok((
                                            None,
                                            Some(BlockedOn::ActiveBody(bodies)),
                                            None,
                                        ));
                                    }
                                }
                                if tx.cursor.at_replay_tail() {
                                    return Ok((None, None, Some(Decision::ReplayEnded)));
                                }
                                if store_live {
                                    return Ok((None, None, Some(Decision::StoreAlreadyLive)));
                                }
                                if deferred_observation {
                                    return Ok((None, Some(BlockedOn::CursorProgress), None));
                                }
                                if let Some(bodies) = tx.active_body_owning_head(
                                    tx.buffered_head_owner(),
                                    owned_claim.expected_parent_start_index(),
                                ) {
                                    return Ok((None, Some(BlockedOn::ActiveBody(bodies)), None));
                                }
                                match tx.deleted_region_contains_start(&owned_claim).await? {
                                    Some(index) if index > tx.cursor.last_replayed_index() => {
                                        // A host subtask must not publish local liveness before
                                        // the guest consumes the surviving positional prefix.
                                        Ok((None, Some(BlockedOn::CursorProgress), None))
                                    }
                                    Some(index) => {
                                        Ok((None, None, Some(Decision::DeletedRegion(index))))
                                    }
                                    None => match tx.decide_missing_start(&owned_claim).await? {
                                        MissingStart::ReplayEnded => {
                                            Ok((None, None, Some(Decision::ReplayEnded)))
                                        }
                                        MissingStart::Blocked(on) => Ok((None, Some(on), None)),
                                    },
                                }
                            }
                            Err(error) => Err(error),
                        }
                    };
                    state
                        .with_claim_tx_admission(
                            &owned_claim,
                            admission.as_ref(),
                            |handle, entry| {
                                on_claim(handle.start_idx(), &entry);
                                (Some((handle, entry)), None, None)
                            },
                            gated,
                        )
                        .await
                })
                .await?;
            if let Some(claimed) = claimed {
                return Ok(ReplayStartClaimOutcome::Claimed {
                    handle: claimed.0,
                    entry: claimed.1,
                });
            }
            match missing {
                Some(Decision::Load(index, revision)) => {
                    // Neither the advance gate nor the state lock is held during page I/O.
                    // Repeat admission and selection before using even a failed load.
                    let entry = self
                        .run_owned_cursor_op(move |state| async move {
                            state.cursor.history.candidate(index).await
                        })
                        .await;
                    selected = Some(SelectedStart {
                        index,
                        revision,
                        entry,
                    });
                    continue;
                }
                Some(Decision::ReplayEnded) => return Ok(ReplayStartClaimOutcome::ReplayEnded),
                Some(Decision::DeletedRegion(start_index)) => {
                    return Ok(ReplayStartClaimOutcome::DeletedRegion { start_index });
                }
                Some(Decision::StoreAlreadyLive) => {
                    return Ok(ReplayStartClaimOutcome::StoreAlreadyLive);
                }
                None => {}
            }
            self.wait_while_blocked(
                blocked.expect("an undecided Start claim is blocked"),
                progress,
            )
            .await?;
        }
    }

    /// Claims the next top-level (unowned) durable-call `Start` matching the expected identity
    /// (function name, durable function type, request presence) and registers a resolver receiver
    /// keyed by the `Start`'s index. See [`CursorTx::claim_start_matching`].
    ///
    /// The claim is identity-based rather than strictly positional because top-level durable calls
    /// may be issued from concurrently running host tasks (e.g. parallel P3 HTTP sends), whose
    /// `Start` entries land in the oplog in network/scheduling order that replay does not
    /// reproduce. The head fast path keeps the serial case positional and free; otherwise the
    /// first not-yet-claimed matching `Start` ahead of the cursor is scan-ahead-claimed.
    /// `Start`s sharing the same identity are claimed in oplog order, preserving the deterministic
    /// per-task initiation order.
    ///
    /// `End` entries carry no function identity, so identity matching must happen here, at claim
    /// time. The request payload is not decoded: `function_name` already pins the request type
    /// (and the `Req` associated type has no `TryFrom<HostRequest>` to decode it generically); the
    /// response is fully type-checked on the `End` side during replay.
    #[cfg(test)]
    pub async fn claim_concurrent_start(
        &self,
        expected_function_name: &HostFunctionName,
        expected_function_type: &DurableFunctionType,
    ) -> Result<ReplayCallHandle, WorkerExecutorError> {
        let (handle, _) = self
            .claim_start(StartClaim::unowned(
                expected_function_name,
                expected_function_type,
            ))
            .await?;
        Ok(handle)
    }

    /// Claims the `Start` of a durable call owned by another durable record (its
    /// `parent_start_index`) by identity instead of position, scan-ahead-claiming a matching
    /// `Start` ahead of the cursor when concurrent host tasks interleaved the live append order.
    /// Matching `Start`s that share the same full identity (several chunks under one parent) are
    /// claimed in oplog order, preserving the deterministic per-parent chain order.
    #[cfg(test)]
    pub async fn claim_owned_concurrent_start(
        &self,
        expected_function_name: &HostFunctionName,
        expected_function_type: &DurableFunctionType,
        parent_start_index: OplogIndex,
    ) -> Result<ReplayCallHandle, WorkerExecutorError> {
        let (handle, _) = self
            .claim_start(StartClaim::owned(
                expected_function_name,
                expected_function_type,
                parent_start_index,
            ))
            .await?;
        Ok(handle)
    }

    /// Claims the next durable-scope `Start` matching exactly the expected name and registers a
    /// resolver awaiter for it, so its matching scope `End` is consumed through
    /// [`Self::await_resolution_outcome`] rather than a positional read. Returns the scope's
    /// begin index and the handle its `end_function` / transaction-terminal awaits.
    ///
    /// Folding scope `End`s into the resolver is what lets a scope `End` be auto-drained by any
    /// cursor driver (so a positional reader never steals a concurrently-replaying sibling call's
    /// terminal, and the scope close never steals a sibling's), at the cost of nothing on the serial
    /// path: when the scope `End` is the entry at the cursor head, awaiting it resolves immediately.
    ///
    /// Every durable scope `Start` consumed during replay leaves a registered awaiter, so its
    /// `End` is always a resolver-routed *awaited terminal* and never an orphan that a parked
    /// awaiter behind it could sleep on until `exhaust_replay_prefix`. The only un-drained terminals the
    /// cursor may leave at its head are then the dedicated-positional-consumer pairs
    /// (`GolemApiFork`).
    #[cfg(test)]
    pub async fn claim_scope_start(
        &self,
        expected_function_name: &HostFunctionName,
        expected_function_type: &DurableFunctionType,
        parent_start_index: Option<OplogIndex>,
    ) -> Result<(OplogIndex, ReplayCallHandle), WorkerExecutorError> {
        let (handle, _) = self
            .claim_start(StartClaim::scope(
                expected_function_name,
                expected_function_type,
                parent_start_index,
            ))
            .await?;
        Ok((handle.start_idx(), handle))
    }

    /// Claims the `Start` of a custom durable invocation by its invocation id and marks it as a
    /// replay-inert subtree root: replay returns the root's persisted result without executing its
    /// body, so the records under it are drained while its resolution is awaited.
    ///
    /// A custom invocation admitted after the live transition while unclaimed retained `Start`s
    /// exist (see `WorkerState::durable_call_is_live`) uses this to adopt its retained `Start` or
    /// fall back to recording a new one.
    pub(crate) async fn claim_custom_start_for_store(
        &self,
        function_name: &HostFunctionName,
        function_type: &DurableFunctionType,
        parent_start_index: Option<OplogIndex>,
        invocation_id: DurableInvocationId,
        store_live: bool,
    ) -> Result<CustomStartClaimOutcome, WorkerExecutorError> {
        let claim = StartClaim::custom_invocation(
            function_name,
            function_type,
            parent_start_index,
            invocation_id,
        );
        match self.claim_start_for_store(claim, store_live).await? {
            ReplayStartClaimOutcome::Claimed { handle, entry } => {
                let OplogEntry::Start {
                    timestamp,
                    function_name,
                    durable_function_type,
                    ..
                } = *entry
                else {
                    unreachable!("claim_start only claims Start entries");
                };
                Ok(CustomStartClaimOutcome::Claimed(ClaimedConcurrentStart {
                    handle,
                    function_name,
                    durable_function_type,
                    timestamp,
                }))
            }
            ReplayStartClaimOutcome::ReplayEnded => Ok(CustomStartClaimOutcome::ReplayEnded),
            ReplayStartClaimOutcome::DeletedRegion { .. }
            | ReplayStartClaimOutcome::StoreAlreadyLive => {
                Ok(CustomStartClaimOutcome::StoreAlreadyLive)
            }
        }
    }
}

/// Outcome of [`ReplayState::claim_custom_start_for_store`].
pub(crate) enum CustomStartClaimOutcome {
    Claimed(ClaimedConcurrentStart),
    /// No `Start` carries the requested invocation id and the cursor is at the replay target: the
    /// invocation is new and must be recorded live.
    ReplayEnded,
    /// No `Start` carries the requested invocation id before the replay target, but the claiming
    /// Store already continued live locally, or the `Start` belongs to a deleted replay region, so
    /// the invocation is new for that Store.
    StoreAlreadyLive,
}

/// The step of the replay that the recorded `entry` stands for.
pub(crate) fn recorded_step(entry: &OplogEntry) -> ReplayStep {
    match entry {
        OplogEntry::AgentInvocationFinished { .. } => ReplayStep::invocation_end(),
        entry => match RecordedStart::of(entry) {
            Some(recorded) => ReplayStep::HostCall(recorded.replay_host_call()),
            None => ReplayStep::described(entry_kind(entry)),
        },
    }
}

/// The name of the kind of `entry`, such as `End`.
pub(crate) fn entry_kind(entry: &OplogEntry) -> String {
    let debug = format!("{entry:?}");
    debug
        .split([' ', '{', '('])
        .next()
        .unwrap_or_default()
        .to_string()
}
