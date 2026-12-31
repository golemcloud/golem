// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use desert_rust::{
    BinaryCodec, BinaryDeserializer, BinaryOutput, BinarySerializer, DeserializationContext,
    SerializationContext,
};
use im::{OrdMap, Vector};

use super::{AgentMode, OwnedAgentId, PendingInvocations};
use crate::base_model::InvocationCreationRecord;
use crate::model::account::{AccountEmail, AccountId};
use crate::model::agent::TypedAgentConfigEntry;
use crate::model::card::{CardId, ReceivedCardTransferIndex, SourceCardTransferIndex};
use crate::model::component::ComponentRevision;
use crate::model::component::PluginInstallationId;
use crate::model::entity::EntityCreationRecord;
use crate::model::environment::EnvironmentId;
use crate::model::oplog::{
    self, AgentResourceId, FilesystemSnapshotName, OplogEntry, OplogIndex, QueuedCardEvent,
};
use crate::model::regions::{DeletedRegions, OplogRegion};
use crate::model::{
    AgentAndFilter, AgentConfigVarsFilter, AgentCreatedAtFilter, AgentEnvFilter, AgentFilter,
    AgentFingerprint, AgentId, AgentIdFilter, AgentKeyFilter, AgentModeFilter, AgentNotFilter,
    AgentOrFilter, AgentResourceDescription, AgentRevisionFilter, AgentStatus, AgentStatusFilter,
    InvocationId, RetryConfig, RetryPolicyState, Timestamp,
};

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct AgentMetadata {
    pub component_id: Option<crate::model::component::ComponentId>,
    pub agent_type_name: Option<crate::model::agent::AgentTypeName>,
    pub canonical_key: Option<String>,
    /// The canonical constructor parameter text of a component agent, without its type name.
    pub constructor_parameters: Option<String>,
    pub agent_id: AgentId,
    pub owner_kind: crate::model::agent::OwnerKind,
    pub env: Vec<(String, String)>,
    pub environment_id: EnvironmentId,
    pub created_by: AccountId,
    pub created_by_email: AccountEmail,
    pub config: Vec<TypedAgentConfigEntry>,
    pub created_at: Timestamp,
    pub parent: Option<AgentId>,
    pub last_known_status: AgentStatusRecord,
    pub fingerprint: AgentFingerprint,
    pub agent_mode: AgentMode,
    pub create_request: oplog::CreateRequest,
    pub standalone_tool: Option<Box<oplog::StandaloneToolInvocation>>,
}

impl AgentMetadata {
    pub fn owned_agent_id(&self) -> OwnedAgentId {
        OwnedAgentId::new(self.environment_id, &self.agent_id)
    }

    /// A fork is forked; otherwise an agent that owns its key is keyed, and every other
    /// owner, ephemeral agents included, was created without a key.
    pub fn origin(&self) -> crate::base_model::agent::AgentOrigin {
        use crate::base_model::agent::AgentOrigin;
        if self.create_request.kind == oplog::CreateRequestKind::Fork {
            AgentOrigin::Forked
        } else if self.canonical_key.is_some() {
            AgentOrigin::Keyed
        } else {
            AgentOrigin::Created
        }
    }

    /// Resolves the persisted type and decodes the persisted constructor parameters.
    pub fn parse_agent_id(
        &self,
        metadata: &crate::model::component_metadata::ComponentMetadata,
    ) -> Result<super::ParsedAgentKey, String> {
        let name = self
            .agent_type_name
            .as_ref()
            .ok_or_else(|| "Owner has no agent type".to_string())?;
        let parameters = self
            .constructor_parameters
            .as_deref()
            .ok_or_else(|| "Owner has no constructor parameters".to_string())?;
        let agent_type = metadata
            .find_agent_type_by_name_ref(name)
            .ok_or_else(|| format!("Agent type not found: {name}"))?;
        super::ParsedAgentKey::parse_parameters(name, parameters, agent_type)
    }
}

impl AgentFilter {
    pub fn matches(&self, metadata: &AgentMetadata) -> bool {
        match self.clone() {
            AgentFilter::Key(AgentKeyFilter { comparator, value }) => metadata
                .canonical_key
                .as_ref()
                .is_some_and(|key| comparator.matches(key, &value)),
            AgentFilter::Id(AgentIdFilter { comparator, value }) => {
                comparator.matches(&metadata.agent_id, &value)
            }
            AgentFilter::Revision(AgentRevisionFilter { comparator, value }) => {
                let revision: ComponentRevision = metadata.last_known_status.component_revision;
                comparator.matches(&revision, &value)
            }
            AgentFilter::Env(AgentEnvFilter {
                name,
                comparator,
                value,
            }) => {
                let mut result = false;
                let name = name.to_lowercase();
                for env_value in metadata.env.clone() {
                    if env_value.0.to_lowercase() == name {
                        result = comparator.matches(&env_value.1, &value);

                        break;
                    }
                }
                result
            }
            AgentFilter::Config(AgentConfigVarsFilter {
                name,
                comparator,
                value,
            }) => {
                let config_value = metadata.config.iter().find_map(|entry| {
                    entry
                        .to_flat_pair()
                        .and_then(|(key, rendered_value)| (key == name).then_some(rendered_value))
                });
                config_value
                    .as_ref()
                    .map(|ev| comparator.matches(ev, &value))
                    .unwrap_or(false)
            }
            AgentFilter::CreatedAt(AgentCreatedAtFilter { comparator, value }) => {
                comparator.matches(&metadata.created_at, &value)
            }
            AgentFilter::Status(AgentStatusFilter { comparator, value }) => {
                comparator.matches(&metadata.last_known_status.reported_status(), &value)
            }
            AgentFilter::Mode(AgentModeFilter { comparator, value }) => {
                comparator.matches(&metadata.agent_mode, &value)
            }
            AgentFilter::Not(AgentNotFilter { filter }) => !filter.matches(metadata),
            AgentFilter::And(AgentAndFilter { filters }) => {
                let mut result = true;
                for filter in filters {
                    if !filter.matches(metadata) {
                        result = false;
                        break;
                    }
                }
                result
            }
            AgentFilter::Or(AgentOrFilter { filters }) => {
                filters.iter().any(|filter| filter.matches(metadata))
            }
        }
    }
}
pub const DEFAULT_RECENT_INVOCATION_RESULTS_CAPACITY: usize = 1024;
pub const DEFAULT_RECENT_FINISHED_TARGETS_CAPACITY: usize = 128;
// Four probes keep the false-positive rate below 2% through 100 times the default exact capacity.
pub const DEFAULT_INVOCATION_RESULT_BLOOM_BITS: usize = 1 << 20;
pub const DEFAULT_INVOCATION_RESULT_BLOOM_HASHES: u8 = 4;

/// A fixed-size, persistent Bloom filter used to prove that unseen idempotency keys are new
/// without consulting the physical invocation-result index. False positives are allowed; false
/// negatives are not.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct InvocationResultBloom {
    words: Vector<u64>,
    bit_count: usize,
    hash_count: u8,
}

impl InvocationResultBloom {
    pub fn new(bit_count: usize, hash_count: u8) -> Self {
        assert!(
            bit_count > 0,
            "invocation result Bloom filter must not be empty"
        );
        assert!(
            hash_count > 0,
            "invocation result Bloom filter must use a hash"
        );
        let word_count = bit_count.div_ceil(u64::BITS as usize);
        Self {
            words: std::iter::repeat_n(0, word_count).collect(),
            bit_count,
            hash_count,
        }
    }

    pub fn insert(&mut self, key: &InvocationId) {
        for bit in self.bit_indexes(key) {
            let word_index = bit / u64::BITS as usize;
            let bit_index = bit % u64::BITS as usize;
            let word = self.words[word_index] | (1u64 << bit_index);
            self.words.set(word_index, word);
        }
    }

    pub fn might_contain(&self, key: &InvocationId) -> bool {
        self.bit_indexes(key).all(|bit| {
            let word_index = bit / u64::BITS as usize;
            let bit_index = bit % u64::BITS as usize;
            self.words[word_index] & (1u64 << bit_index) != 0
        })
    }

    fn bit_indexes(&self, key: &InvocationId) -> impl Iterator<Item = usize> + use<> {
        let digest = blake3::hash(key.0.as_bytes());
        let bytes = digest.as_bytes();
        let first = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let second = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) | 1;
        let bit_count = self.bit_count as u64;
        let hash_count = self.hash_count;
        (0..hash_count).map(move |index| {
            first
                .wrapping_add((index as u64).wrapping_mul(second))
                .wrapping_rem(bit_count) as usize
        })
    }
}

impl Default for InvocationResultBloom {
    fn default() -> Self {
        Self::new(
            DEFAULT_INVOCATION_RESULT_BLOOM_BITS,
            DEFAULT_INVOCATION_RESULT_BLOOM_HASHES,
        )
    }
}

// A deterministic approximation of the persistent tree node, pointers, and scalar value. Dynamic
// UUID bytes are accounted for separately. This only controls when the representation
// switches; neither correctness nor the eventual memory bound depends on exact allocator sizing.
const INVOCATION_RESULT_MAP_ENTRY_OVERHEAD_BYTES: usize = 64;

pub use golem_schema::schema::tool::MAX_INVOCATION_OPERATION_BYTES;

/// What an invocation runs, from its accepted request.
#[derive(Clone, Debug, PartialEq, Eq, Hash, BinaryCodec)]
pub enum InvocationOperation {
    /// An agent method, named by its method name.
    Method(String),
    /// The agent's constructor.
    Constructor,
    /// An agent-hosted tool, named `tool:<tool>/<command path>`.
    Tool(String),
    /// Work of the executor itself, such as a snapshot or oplog processing. It is not listed.
    Internal,
}

impl InvocationOperation {
    /// The operation of a tool invocation of `command_path` on `tool_name`.
    pub fn tool(tool_name: &impl std::fmt::Display, command_path: &[String]) -> Self {
        Self::Tool(Self::tool_operation(tool_name, command_path))
    }

    /// The operation string that keyed invocation IDs of a tool invocation are derived from.
    pub fn tool_operation(tool_name: &impl std::fmt::Display, command_path: &[String]) -> String {
        golem_schema::schema::tool::tool_operation(tool_name, command_path)
    }

    /// The operation that keyed invocation IDs are derived from: the method name or the tool
    /// operation. The constructor and internal work have none.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Method(name) | Self::Tool(name) => Some(name),
            Self::Constructor | Self::Internal => None,
        }
    }

    pub fn is_listed(&self) -> bool {
        !matches!(self, Self::Internal)
    }

    fn kept_bytes(operation: &Option<Self>) -> usize {
        operation.as_ref().and_then(Self::name).map_or(0, str::len)
    }
}

/// How an invocation ended, from the entry that holds its result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum InvocationEnd {
    /// `AgentInvocationFinished`: the method returned its result, which can be a declared error.
    Completed,
    /// `AgentInvocationFailed`, `Exited`, or the rejection `Error` of a request.
    Failed,
    /// `CancelPendingInvocation`: the invocation was withdrawn before it started.
    Withdrawn,
    /// A retry marker `Error` of the running invocation. It stays its result only when the
    /// retries are exhausted.
    Retrying,
    /// `AgentInvocationFinished` with `awaits_settlement`, after which the agent gave up during
    /// the background work of the invocation, before its `AgentInvocationSettled`. `failure` is
    /// the give-up entry: an `Error` that names no invocation and has an exhausted retry state, or
    /// `Exited`. The recorded result stays at `terminal`.
    BackgroundFailed { failure: OplogIndex },
    /// The invocation ended because a cancel request reached it: an `AgentInvocationFailed` of a
    /// method, or the failure of the constructor, with `AgentError::Cancelled`. A give-up during
    /// the background work of the invocation leaves it cancelled.
    Cancelled,
}

/// Where an invocation result lies in the oplog, and what lists the invocation without reading
/// the oplog.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct InvocationResultPosition {
    /// The attempt and log positions of a failed result, including a background give-up.
    pub stderr: VecDeque<(OplogIndex, OplogIndex)>,
    /// The entry that holds the result. It is the last change of the invocation, except for a
    /// background failure (see [`Self::last_change`]).
    pub terminal: OplogIndex,
    /// The `AgentInvocationStarted` or `PendingAgentInvocation` entry that holds the accepted
    /// request, so a duplicate request is compared with it without searching the oplog. `None`
    /// when the fold that found the result did not see the request.
    pub request: Option<OplogIndex>,
    pub end: InvocationEnd,
    /// `None` for a manual update, or a request the fold did not see. Deployment bounds the
    /// operation by [`MAX_INVOCATION_OPERATION_BYTES`].
    pub operation: Option<InvocationOperation>,
    /// The timestamp of the acceptance entry, when the fold saw it.
    pub accepted_at: Option<Timestamp>,
    /// The creation record of the acceptance entry, when it has one and the fold saw it.
    pub creation_record: Option<InvocationCreationRecord>,
    /// The timestamp of the last change: of `terminal`, or of the give-up entry of a background
    /// failure.
    pub changed_at: Timestamp,
}

impl InvocationResultPosition {
    /// The last entry that changed the invocation: the give-up entry of a background failure,
    /// `terminal` otherwise.
    pub fn last_change(&self) -> OplogIndex {
        match self.end {
            InvocationEnd::BackgroundFailed { failure } => failure,
            _ => self.terminal,
        }
    }
}

/// The accepted request of an invocation that has no result yet.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct InvocationRequestRef {
    /// The `AgentInvocationStarted` entry of a running invocation, or the
    /// `PendingAgentInvocation` entry of a pending one.
    pub index: OplogIndex,
    /// The timestamp of the `PendingAgentInvocation` entry, or of the `AgentInvocationStarted`
    /// entry when the fold did not see the pending one.
    pub accepted_at: Timestamp,
    /// `None` for a manual update.
    pub operation: Option<InvocationOperation>,
    /// The creation record of the `PendingAgentInvocation` entry, when it has one.
    pub creation_record: Option<InvocationCreationRecord>,
}

/// An invocation that started and has not settled.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct RunningInvocation {
    key: InvocationId,
    request: InvocationRequestRef,
    phase: RunningPhase,
}

impl RunningInvocation {
    pub fn key(&self) -> &InvocationId {
        &self.key
    }

    /// The accepted request. Its `index` is the `AgentInvocationStarted` entry.
    pub fn request(&self) -> &InvocationRequestRef {
        &self.request
    }

    pub fn phase(&self) -> &RunningPhase {
        &self.phase
    }

    /// Whether the invocation has no result yet.
    pub fn is_executing(&self) -> bool {
        matches!(self.phase, RunningPhase::Executing { .. })
    }

    /// Whether a cancel request can still reach the invocation's code: it executes, or its
    /// background work runs. A settling invocation whose background work the agent gave up does
    /// not run any code again.
    pub fn accepts_cancel_request(&self) -> bool {
        match &self.phase {
            RunningPhase::Executing { .. } => true,
            RunningPhase::Settling { given_up, .. } => !given_up,
        }
    }

    /// The `AgentInvocationReturned` entry of an executing invocation whose returned value was
    /// recorded before its result.
    pub fn returned(&self) -> Option<OplogIndex> {
        match &self.phase {
            RunningPhase::Executing { returned, .. } => *returned,
            RunningPhase::Settling { .. } => None,
        }
    }
}

/// How far a running invocation got.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub enum RunningPhase {
    /// The invocation has no result yet. `last_change` is the last entry that changed its state:
    /// its start, a retry, an interruption or a suspension. `returned` is its
    /// `AgentInvocationReturned` entry, when its returned value was recorded before its result.
    Executing {
        last_change: OplogIndex,
        last_change_at: Timestamp,
        returned: Option<OplogIndex>,
    },
    /// The invocation's result was recorded at the export's return
    /// (`AgentInvocationFinished` or `AgentInvocationFailed` with `awaits_settlement`) and its
    /// background work has not settled: no `AgentInvocationSettled` followed it. `result` is the
    /// position of the recorded result, or [`InvocationEnd::BackgroundFailed`] after the agent
    /// gave up during the background work of a successful result. `given_up` records a give-up
    /// for any result: no code of the invocation runs again.
    Settling {
        result: InvocationResultPosition,
        given_up: bool,
    },
}

/// An agent incarnation that waits, suspended, on the result of one of this agent's invocations.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct RpcWaiter {
    pub owned_agent_id: OwnedAgentId,
    pub fingerprint: AgentFingerprint,
}

/// The invocations that started and have not settled, by their `AgentInvocationStarted` entry.
/// The agent runs while it holds one.
#[derive(Clone, Debug, Default, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct RunningInvocations {
    by_start: std::collections::BTreeMap<OplogIndex, RunningInvocation>,
}

impl RunningInvocations {
    /// Starts the invocation `key` of `request`, whose `index` is its `AgentInvocationStarted`
    /// entry, written at `started_at`.
    pub fn start(
        &mut self,
        key: InvocationId,
        request: InvocationRequestRef,
        started_at: Timestamp,
    ) {
        let index = request.index;
        self.by_start.insert(
            index,
            RunningInvocation {
                key,
                request,
                phase: RunningPhase::Executing {
                    last_change: index,
                    last_change_at: started_at,
                    returned: None,
                },
            },
        );
    }

    /// Ends the invocation `key` at its recorded result. An invocation whose result awaits
    /// settlement settles with `settling`, also when its start was not seen; any other leaves the
    /// running invocations.
    pub fn end(&mut self, key: &InvocationId, settling: Option<InvocationResultPosition>) {
        let start = self.start_of(key);
        match (start, settling) {
            (Some(start), Some(result)) => {
                if let Some(running) = self.by_start.get_mut(&start) {
                    running.phase = RunningPhase::Settling {
                        result,
                        given_up: false,
                    };
                }
            }
            (None, Some(result)) => {
                let request = InvocationRequestRef {
                    index: result.request.unwrap_or(result.terminal),
                    accepted_at: result.accepted_at.unwrap_or(result.changed_at),
                    operation: result.operation.clone(),
                    creation_record: result.creation_record.clone(),
                };
                self.by_start.insert(
                    request.index,
                    RunningInvocation {
                        key: *key,
                        request,
                        phase: RunningPhase::Settling {
                            result,
                            given_up: false,
                        },
                    },
                );
            }
            (Some(start), None) => {
                self.by_start.remove(&start);
            }
            (None, None) => {}
        }
    }

    /// Settles the invocation `key`: its `AgentInvocationSettled`.
    pub fn settle(&mut self, key: &InvocationId) {
        if let Some(start) = self.start_of(key) {
            self.by_start.remove(&start);
        }
    }

    /// Records the `AgentInvocationReturned` entry at `index` of the executing invocation `key`.
    pub fn record_returned(&mut self, key: &InvocationId, index: OplogIndex) {
        if let Some(RunningPhase::Executing { returned, .. }) = self
            .by_start
            .values_mut()
            .find(|running| running.key == *key)
            .map(|running| &mut running.phase)
        {
            *returned = Some(index);
        }
    }

    /// Records that the entry at `index`, written at `changed_at`, changed the state of the
    /// executing invocation `key`.
    pub fn record_change(&mut self, key: &InvocationId, index: OplogIndex, changed_at: Timestamp) {
        if let Some(running) = self
            .by_start
            .values_mut()
            .find(|running| running.key == *key)
        {
            running.record_change(index, changed_at);
        }
    }

    /// Records that the entry at `index`, written at `changed_at`, changed the state of every
    /// executing invocation: a trap of the agent, an interruption, a suspension or a resumption.
    pub fn record_change_of_all(&mut self, index: OplogIndex, changed_at: Timestamp) {
        for running in self.by_start.values_mut() {
            running.record_change(index, changed_at);
        }
    }

    /// Records the give-up entry `failure`, written at `changed_at`, on every settling invocation.
    /// A settling successful result becomes [`InvocationEnd::BackgroundFailed`]; the changed
    /// results are returned. The first give-up stays the failure.
    pub fn fail_settling(
        &mut self,
        failure: OplogIndex,
        changed_at: Timestamp,
    ) -> Vec<(InvocationId, InvocationResultPosition)> {
        self.by_start
            .values_mut()
            .filter_map(|running| match &mut running.phase {
                RunningPhase::Settling { result, given_up } => {
                    *given_up = true;
                    if result.end != InvocationEnd::Completed {
                        return None;
                    }
                    *result = InvocationResultPosition {
                        end: InvocationEnd::BackgroundFailed { failure },
                        changed_at,
                        ..result.clone()
                    };
                    Some((running.key, result.clone()))
                }
                _ => None,
            })
            .collect()
    }

    /// The running invocation `key`, executing or settling.
    pub fn get(&self, key: &InvocationId) -> Option<&RunningInvocation> {
        self.by_start.values().find(|running| running.key == *key)
    }

    /// Whether the invocation `key` started and has no result yet.
    pub fn is_executing(&self, key: &InvocationId) -> bool {
        self.get(key).is_some_and(RunningInvocation::is_executing)
    }

    /// The invocations that have no result yet, in the order they started.
    pub fn executing(&self) -> impl Iterator<Item = &RunningInvocation> {
        self.by_start
            .values()
            .filter(|running| running.is_executing())
    }

    /// The invocations whose background work has not settled, in the order they started.
    pub fn settling(&self) -> impl Iterator<Item = &RunningInvocation> {
        self.by_start
            .values()
            .filter(|running| !running.is_executing())
    }

    /// Every running invocation, in the order they started.
    pub fn iter(&self) -> impl Iterator<Item = &RunningInvocation> {
        self.by_start.values()
    }

    pub fn is_empty(&self) -> bool {
        self.by_start.is_empty()
    }

    fn start_of(&self, key: &InvocationId) -> Option<OplogIndex> {
        self.by_start
            .iter()
            .find(|(_, running)| running.key == *key)
            .map(|(start, _)| *start)
    }
}

impl RunningInvocation {
    fn record_change(&mut self, index: OplogIndex, changed_at: Timestamp) {
        if let RunningPhase::Executing {
            last_change,
            last_change_at,
            ..
        } = &mut self.phase
        {
            *last_change = index;
            *last_change_at = changed_at;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
enum InvocationResultMembershipState {
    Exact {
        by_key: OrdMap<InvocationId, InvocationResultPosition>,
        key_bytes: usize,
    },
    Indexed {
        recent_by_key: OrdMap<InvocationId, InvocationResultPosition>,
        /// The recent results by their last change, so the truncated ones are exactly those that
        /// last changed before every retained one.
        recent_by_index: OrdMap<OplogIndex, InvocationId>,
        bloom: InvocationResultBloom,
    },
}

/// An exact projection of completed invocation results that switches to a bounded representation
/// once the estimated exact-map footprint exceeds the Bloom filter plus its recent exact entries.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct InvocationResultMembership {
    state: InvocationResultMembershipState,
    capacity: usize,
    bloom_bits: usize,
    bloom_hashes: u8,
    change_generation: u64,
    /// Number of revert entries folded into this status. It identifies the current oplog branch
    /// so physical and hydrated result entries from an earlier branch are never reused.
    revert_generation: u64,
}

impl InvocationResultMembership {
    pub fn new(capacity: usize, bloom_bits: usize, bloom_hashes: u8) -> Self {
        Self {
            state: InvocationResultMembershipState::Exact {
                by_key: OrdMap::new(),
                key_bytes: 0,
            },
            capacity,
            bloom_bits,
            bloom_hashes,
            change_generation: 0,
            revert_generation: 0,
        }
    }

    pub fn get(&self, key: &InvocationId) -> Option<&OplogIndex> {
        self.position(key).map(|position| &position.terminal)
    }

    pub fn position(&self, key: &InvocationId) -> Option<&InvocationResultPosition> {
        match &self.state {
            InvocationResultMembershipState::Exact { by_key, .. } => by_key.get(key),
            InvocationResultMembershipState::Indexed { recent_by_key, .. } => {
                recent_by_key.get(key)
            }
        }
    }

    pub fn contains_key(&self, key: &InvocationId) -> bool {
        self.get(key).is_some()
    }

    pub fn insert(&mut self, key: InvocationId, position: InvocationResultPosition) {
        self.change_generation = self.change_generation.wrapping_add(1);
        match &mut self.state {
            InvocationResultMembershipState::Exact { by_key, key_bytes } => {
                *key_bytes = key_bytes.saturating_add(Self::entry_bytes(&position));
                if let Some(previous) = by_key.insert(key, position) {
                    *key_bytes = key_bytes.saturating_sub(Self::entry_bytes(&previous));
                }
                self.promote_if_needed();
            }
            InvocationResultMembershipState::Indexed {
                recent_by_key,
                recent_by_index,
                bloom,
            } => {
                bloom.insert(&key);
                if let Some(previous) = recent_by_key.remove(&key) {
                    recent_by_index.remove(&previous.last_change());
                }
                recent_by_index.insert(position.last_change(), key);
                recent_by_key.insert(key, position);
                Self::truncate_recent(self.capacity, recent_by_key, recent_by_index);
            }
        }
    }

    pub fn might_contain(&self, key: &InvocationId) -> bool {
        match &self.state {
            InvocationResultMembershipState::Exact { by_key, .. } => by_key.contains_key(key),
            InvocationResultMembershipState::Indexed { bloom, .. } => bloom.might_contain(key),
        }
    }

    pub fn is_exact_complete(&self) -> bool {
        matches!(self.state, InvocationResultMembershipState::Exact { .. })
    }

    /// The oldest last change of a retained result. Every result that changed after it is
    /// retained.
    pub fn oldest_retained_index(&self) -> Option<OplogIndex> {
        match &self.state {
            InvocationResultMembershipState::Exact { by_key, .. } => {
                by_key.values().map(|position| position.last_change()).min()
            }
            InvocationResultMembershipState::Indexed {
                recent_by_index, ..
            } => recent_by_index.get_min().map(|(index, _)| *index),
        }
    }

    /// Changes whenever a result is added to or removed from the exact membership. It allows
    /// in-process admission checks to ignore unrelated oplog commits while still detecting that a
    /// result may have appeared and subsequently been evicted.
    pub fn change_generation(&self) -> u64 {
        self.change_generation
    }

    /// Returns the number of revert entries folded into this status. A change means cached result
    /// entries may belong to an obsolete oplog branch even when their indexes still exist.
    pub fn revert_generation(&self) -> u64 {
        self.revert_generation
    }

    pub fn set_revert_generation(&mut self, generation: u64) {
        self.revert_generation = generation;
    }

    pub fn iter(&self) -> impl Iterator<Item = (&InvocationId, &InvocationResultPosition)> {
        match &self.state {
            InvocationResultMembershipState::Exact { by_key, .. } => by_key.iter(),
            InvocationResultMembershipState::Indexed { recent_by_key, .. } => recent_by_key.iter(),
        }
    }

    pub fn keys(&self) -> impl Iterator<Item = &InvocationId> {
        match &self.state {
            InvocationResultMembershipState::Exact { by_key, .. } => by_key.keys(),
            InvocationResultMembershipState::Indexed { recent_by_key, .. } => recent_by_key.keys(),
        }
    }

    pub fn len(&self) -> usize {
        match &self.state {
            InvocationResultMembershipState::Exact { by_key, .. } => by_key.len(),
            InvocationResultMembershipState::Indexed { recent_by_key, .. } => recent_by_key.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn remove(&mut self, key: &InvocationId) -> Option<InvocationResultPosition> {
        let position = match &mut self.state {
            InvocationResultMembershipState::Exact { by_key, key_bytes } => {
                let position = by_key.remove(key)?;
                *key_bytes = key_bytes.saturating_sub(Self::entry_bytes(&position));
                position
            }
            InvocationResultMembershipState::Indexed {
                recent_by_key,
                recent_by_index,
                ..
            } => {
                let position = recent_by_key.remove(key)?;
                recent_by_index.remove(&position.last_change());
                position
            }
        };
        self.change_generation = self.change_generation.wrapping_add(1);
        Some(position)
    }

    /// The bytes of an exact entry beyond the fixed overhead: its key, its operation, its
    /// creation record and its stderr ranges.
    fn entry_bytes(position: &InvocationResultPosition) -> usize {
        size_of::<InvocationId>()
            + InvocationOperation::kept_bytes(&position.operation)
            + position
                .creation_record
                .as_ref()
                .map_or(0, |record| record.0.len())
            + position.stderr.len() * size_of::<(OplogIndex, OplogIndex)>()
    }

    fn promote_if_needed(&mut self) {
        let InvocationResultMembershipState::Exact { by_key, key_bytes } = &self.state else {
            return;
        };
        let count = by_key.len();
        if count == 0 {
            return;
        }
        let exact_bytes = key_bytes
            .saturating_add(count.saturating_mul(INVOCATION_RESULT_MAP_ENTRY_OVERHEAD_BYTES));
        let retained = count.min(self.capacity);
        let average_key_bytes = key_bytes.div_ceil(count);
        let indexed_bytes =
            self.bloom_bits
                .div_ceil(u8::BITS as usize)
                .saturating_add(retained.saturating_mul(2usize.saturating_mul(
                    INVOCATION_RESULT_MAP_ENTRY_OVERHEAD_BYTES.saturating_add(average_key_bytes),
                )));
        if exact_bytes <= indexed_bytes {
            return;
        }

        let mut bloom = InvocationResultBloom::new(self.bloom_bits, self.bloom_hashes);
        let mut by_index: Vec<_> = by_key
            .iter()
            .map(|(key, position)| {
                bloom.insert(key);
                (position.clone(), *key)
            })
            .collect();
        by_index.sort_unstable_by_key(|(position, _)| position.last_change());
        let mut recent_by_key = OrdMap::new();
        let mut recent_by_index = OrdMap::new();
        for (position, key) in by_index.into_iter().rev().take(self.capacity) {
            recent_by_index.insert(position.last_change(), key);
            recent_by_key.insert(key, position);
        }
        self.state = InvocationResultMembershipState::Indexed {
            recent_by_key,
            recent_by_index,
            bloom,
        };
    }

    fn truncate_recent(
        capacity: usize,
        recent_by_key: &mut OrdMap<InvocationId, InvocationResultPosition>,
        recent_by_index: &mut OrdMap<OplogIndex, InvocationId>,
    ) {
        while recent_by_key.len() > capacity {
            let Some((oldest_index, oldest_key)) =
                recent_by_index.get_min().map(|(index, key)| (*index, *key))
            else {
                break;
            };
            recent_by_index.remove(&oldest_index);
            recent_by_key.remove(&oldest_key);
        }
    }
}

impl Default for InvocationResultMembership {
    fn default() -> Self {
        Self::new(
            DEFAULT_RECENT_INVOCATION_RESULTS_CAPACITY,
            DEFAULT_INVOCATION_RESULT_BLOOM_BITS,
            DEFAULT_INVOCATION_RESULT_BLOOM_HASHES,
        )
    }
}

/// The newest automatic snapshot entry in the oplog, with the filesystem snapshot that it names
/// and the confirmation of that snapshot.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct AutomaticSnapshot {
    /// The index of the `Snapshot` entry.
    pub index: OplogIndex,
    /// The time of the `Snapshot` entry.
    pub timestamp: Timestamp,
    /// The component revision that made the entry.
    pub component_revision: ComponentRevision,
    /// The filesystem snapshot that the entry names, with its confirmation.
    pub files: SnapshotFiles,
    /// The bootstrap range that the entry names.
    pub bootstrap: Option<OplogRegion>,
}

/// The filesystem snapshot that an automatic snapshot entry names, with its confirmation. Only a
/// named snapshot can be confirmed.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub enum SnapshotFiles {
    /// The entry names no filesystem snapshot: it has no filesystem capture.
    Unnamed,
    /// The entry names this filesystem snapshot, and no `SnapshotConfirmed` entry confirmed it.
    Unconfirmed(FilesystemSnapshotName),
    /// A `SnapshotConfirmed` entry with the same name follows the entry.
    Confirmed(FilesystemSnapshotName),
}

impl SnapshotFiles {
    /// The files of a new entry that names `name`, before any confirmation.
    pub fn named(name: Option<FilesystemSnapshotName>) -> Self {
        name.map_or(Self::Unnamed, Self::Unconfirmed)
    }

    /// The name of the filesystem snapshot, when the entry names one.
    pub fn name(&self) -> Option<&FilesystemSnapshotName> {
        match self {
            Self::Unnamed => None,
            Self::Unconfirmed(name) | Self::Confirmed(name) => Some(name),
        }
    }

    /// The files after a `SnapshotConfirmed` entry of `name`: confirmed when the entry names
    /// `name` and is unconfirmed, and unchanged otherwise.
    pub fn confirmed(self, name: &FilesystemSnapshotName) -> Self {
        match self {
            Self::Unconfirmed(own) if &own == name => Self::Confirmed(own),
            files => files,
        }
    }
}

impl AutomaticSnapshot {
    /// The entry as a baseline of a start, when it is usable: its filesystem snapshot is
    /// confirmed, or it names none.
    pub fn into_usable(self) -> Option<UsableAutomaticSnapshot> {
        let filesystem_snapshot = match self.files {
            SnapshotFiles::Unnamed => None,
            SnapshotFiles::Confirmed(name) => Some(name),
            SnapshotFiles::Unconfirmed(_) => return None,
        };
        Some(UsableAutomaticSnapshot {
            index: self.index,
            component_revision: self.component_revision,
            filesystem_snapshot,
            bootstrap: self.bootstrap,
        })
    }
}

/// An automatic snapshot entry that a start can use as its baseline: its filesystem snapshot is
/// confirmed, or it has no filesystem snapshot name.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct UsableAutomaticSnapshot {
    /// The index of the `Snapshot` entry.
    pub index: OplogIndex,
    /// The component revision that made the entry.
    pub component_revision: ComponentRevision,
    /// The filesystem snapshot name of the entry, which a `SnapshotConfirmed` entry confirmed.
    /// `None` when the entry has no filesystem snapshot name.
    pub filesystem_snapshot: Option<FilesystemSnapshotName>,
    /// The bootstrap range that the entry names.
    pub bootstrap: Option<OplogRegion>,
}

/// Whether a webhook accepts requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum WebhookState {
    Open,
    /// A one-shot webhook that accepted its request.
    Used,
    Closed,
}

/// A webhook of the owner, folded from its oplog.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct WebhookRecord {
    pub kind: crate::model::webhook::WebhookKind,
    pub options: crate::model::webhook::WebhookOptions,
    pub state: WebhookState,
    /// The accepted requests whose delivery has not buffered them.
    pub pending_count: u64,
    /// The bytes of those requests ([`crate::model::webhook::WebhookRequest::size_bytes`]).
    pub pending_bytes: u64,
    /// While the gate is closed, the next delivery of the webhook stays pending.
    pub gate_open: bool,
    /// The queued requests that Golem removed because they outlived the age bound.
    pub removed_by_age: u64,
    /// The requests that Golem removed after their reruns exhausted the retry policy.
    pub removed_after_failure: u64,
}

/// Whether a promise still accepts a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
pub enum PromiseState {
    Open,
    /// The `PromiseCompleted` entry of the first send.
    Sent(OplogIndex),
}

/// A promise of the owner, folded from its oplog.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct PromiseRecord {
    /// The `PromiseCreated` entry, which holds the schema of the value.
    pub schema_entry: OplogIndex,
    pub schema: oplog::OplogPayload<crate::schema::SchemaGraph>,
    pub state: PromiseState,
    /// The invocation that created the promise. The promise belongs to the owner and stays
    /// open after this invocation ends.
    pub creating_invocation_id: InvocationId,
}

/// A webhook delivery whose request counts against the queued bounds of its webhook.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct QueuedWebhookDelivery {
    pub webhook_number: u64,
    pub request_bytes: u64,
}

/// A webhook or a promise that takes no more sends. A promise finishes at its first send. A
/// webhook finishes when it is closed or used and no delivery of it is queued.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub enum FinishedTarget {
    Webhook(WebhookRecord),
    Promise(PromiseRecord),
}

/// A finished webhook or promise of the owner, with the entry that finished it.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct FinishedTargetRecord {
    pub number: u64,
    pub finished_at: OplogIndex,
    pub target: FinishedTarget,
}

/// The webhooks and promises of the owner that finished most recently, in the order of the
/// entries that finished them. Above the capacity, the oldest record leaves the set.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct FinishedTargets {
    recent: VecDeque<FinishedTargetRecord>,
    capacity: usize,
    /// Whether a record left the set because of the capacity.
    evicted: bool,
}

impl FinishedTargets {
    pub fn new(capacity: usize) -> Self {
        Self {
            recent: VecDeque::new(),
            capacity,
            evicted: false,
        }
    }

    pub fn get(&self, number: u64) -> Option<&FinishedTargetRecord> {
        self.recent.iter().find(|record| record.number == number)
    }

    /// Adds the target `number`, which the entry `finished_at` finished. With `evicts`, the
    /// oldest record leaves the set when it is full.
    pub fn insert(
        &mut self,
        number: u64,
        finished_at: OplogIndex,
        target: FinishedTarget,
        evicts: bool,
    ) {
        self.recent.push_back(FinishedTargetRecord {
            number,
            finished_at,
            target,
        });
        while evicts && self.recent.len() > self.capacity {
            self.recent.pop_front();
            self.evicted = true;
        }
    }

    /// Closes the finished webhook `number` when the set holds it: a used one-shot webhook can
    /// be closed after its delivery.
    pub fn close_webhook(&mut self, number: u64) {
        if let Some(FinishedTargetRecord {
            target: FinishedTarget::Webhook(webhook),
            ..
        }) = self
            .recent
            .iter_mut()
            .find(|record| record.number == number)
        {
            webhook.state = WebhookState::Closed;
        }
    }

    /// Whether a record left the set because of the capacity. Only then can a number below the
    /// next number belong to a finished target that the set does not hold.
    pub fn evicted(&self) -> bool {
        self.evicted
    }

    pub fn iter(&self) -> impl Iterator<Item = &FinishedTargetRecord> {
        self.recent.iter()
    }

    pub fn len(&self) -> usize {
        self.recent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.recent.is_empty()
    }
}

impl Default for FinishedTargets {
    fn default() -> Self {
        Self::new(DEFAULT_RECENT_FINISHED_TARGETS_CAPACITY)
    }
}

/// A `ToolResultContract` entry and the last entry that names it.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct ToolResultContractRef {
    pub digest: [u8; 32],
    /// `None` while no entry names the contract.
    pub last_use: Option<OplogIndex>,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct InvocationPayloadRef {
    pub invocation_id: InvocationId,
    pub operation: crate::model::InvocationRequestOperation,
    pub payload: oplog::OplogPayload<crate::model::StoredAgentInvocationPayload>,
}

impl InvocationPayloadRef {
    pub fn from_entry(entry: &OplogEntry) -> Option<Self> {
        match entry {
            OplogEntry::PendingAgentInvocation {
                invocation_id,
                operation,
                payload,
                ..
            }
            | OplogEntry::AgentInvocationStarted {
                invocation_id,
                operation,
                payload,
                ..
            } => Some(Self {
                invocation_id: *invocation_id,
                operation: operation.as_ref().clone(),
                payload: payload.reference(),
            }),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct PendingInvocationContext {
    pub trace_id: crate::model::invocation_context::TraceId,
    pub trace_states: Vec<String>,
    pub invocation_context: Vec<oplog::SpanData>,
    pub ancestors: crate::base_model::InvocationAncestors,
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct SnapshotRecord {
    pub data: oplog::OplogPayload<Vec<u8>>,
    pub mime_type: String,
    pub active_cards: Vec<crate::model::card::StoredCard>,
    pub wallet_generation: u64,
}

/// Only active requests, queued updates and selectable recovery baselines keep payload references.
#[derive(Clone, Debug, Default, PartialEq, BinaryCodec)]
pub struct WorkerHistory {
    pub initialization: Option<(OplogIndex, InvocationId)>,
    pub requests: BTreeMap<OplogIndex, Arc<InvocationPayloadRef>>,
    pub pending_contexts: BTreeMap<OplogIndex, Arc<PendingInvocationContext>>,
    pub updates:
        BTreeMap<OplogIndex, Arc<(oplog::UpdateDescription, crate::model::caller::Caller)>>,
    pub snapshots: BTreeMap<OplogIndex, Arc<SnapshotRecord>>,
    pub stderr: StderrHistory,
}

impl WorkerHistory {
    pub fn snapshot_payload(
        &self,
        index: OplogIndex,
    ) -> Option<(&oplog::OplogPayload<Vec<u8>>, &str)> {
        if let Some(snapshot) = self.snapshots.get(&index) {
            return Some((&snapshot.data, &snapshot.mime_type));
        }
        match &self.updates.get(&index)?.0 {
            oplog::UpdateDescription::SnapshotBased {
                payload, mime_type, ..
            } => Some((payload, mime_type)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct RecordedError {
    pub index: OplogIndex,
    pub error: oplog::AgentError,
    pub retry_from: OplogIndex,
    pub stderr: VecDeque<(OplogIndex, OplogIndex)>,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct StderrHistory {
    pub error_boundary: Option<OplogIndex>,
    pub last_error: Option<Arc<RecordedError>>,
    pub invocation: Option<(InvocationId, OplogIndex)>,
    /// (invocation start, log entry), so expiry can discard an entire partial attempt.
    pub logs: VecDeque<(OplogIndex, OplogIndex)>,
    pub limit: u64,
}

impl Default for StderrHistory {
    fn default() -> Self {
        Self {
            error_boundary: None,
            last_error: None,
            invocation: None,
            logs: VecDeque::new(),
            limit: 128,
        }
    }
}

/// Contains status information about a worker according to a given oplog index.
///
/// This status is just cached information, all fields must be computable by the oplog alone.
/// By having an associated oplog_idx, the cached information can be used together with the
/// tail of the oplog to determine the actual status of the worker.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct AgentStatusRecord {
    pub history: WorkerHistory,
    /// The agent's own ID, from its `Create` entry. `None` before the `Create` entry is folded.
    pub agent_id: Option<crate::model::AgentId>,
    pub status: AgentStatus,
    pub last_error_kind: Option<crate::base_model::oplog::OplogErrorKind>,
    /// The time of the entry that established the current failed or exited state, including
    /// failures before an invocation starts. Cleared when execution leaves that state.
    pub terminal_failure_at: Option<Timestamp>,
    /// The oplog index of the entry identified by `terminal_failure_at`.
    pub terminal_failure_index: Option<OplogIndex>,
    /// The oplog index of the `Suspend` entry that established the current suspended state.
    /// Cleared when execution leaves that state.
    pub suspend_index: Option<OplogIndex>,
    pub skipped_regions: DeletedRegions,
    pub overridden_retry_config: Option<RetryConfig>,
    pub pending_invocations: PendingInvocations,
    pub pending_card_events: Vec<PendingCardEventRef>,
    pub pending_updates: VecDeque<PendingUpdateRef>,
    pub failed_updates: Vec<FailedUpdateRecord>,
    pub successful_updates: Vec<SuccessfulUpdateRecord>,
    /// The index and the revision of each entry at which a read of the oplog switches the
    /// component revision that it decodes the next entries with
    /// (`OplogEntry::specifies_component_revision`), in oplog order. Unlike `successful_updates`,
    /// it keeps the entries in deleted regions, because a read returns these entries too. A read
    /// that starts after index 1 takes the revision at its start from it.
    pub component_revision_switches: Vec<(OplogIndex, ComponentRevision)>,
    pub invocation_results: InvocationResultMembership,
    pub received_card_transfers: ReceivedCardTransferIndex,
    pub source_card_transfers: SourceCardTransferIndex,
    pub secret_stand_ins: Vec<crate::base_model::oplog::secret::SecretStandInMapping>,
    /// The `ToolResultContract` entries by index. Like `component_revision_switches`, it keeps the
    /// contracts and the uses in deleted regions, because a read returns these entries too.
    pub tool_result_contracts: BTreeMap<OplogIndex, ToolResultContractRef>,
    pub entity_replay_progress: EntityReplayProgress,
    /// The creation records of the agent's tool invocations, by their `Start` entry. A record
    /// stays after its invocation ended, also when a snapshot lets replay skip the `Start`; only
    /// a revert of the `Start` removes it.
    pub tool_creation_records: OrdMap<OplogIndex, EntityCreationRecord>,
    /// The links from addresses to the hostnames that the address lookups of the primary Store
    /// returned them for. A Store that starts takes them, so its hostname grants match the same
    /// raw-socket connects as in the run that recorded the lookups.
    pub resolved_names: super::ResolvedNameIndex,
    pub durable_stream_sessions: DurableStreamSessionIndex,
    pub awaited_rpc: crate::model::oplog::AwaitedRpcState,
    pub export_fork_admissions: ExportForkAdmissions,
    pub has_durable_stream_history: bool,
    /// Set by the first `Restart` entry. An ephemeral agent appends and commits `Restart` before
    /// any of its guest code runs, so a set bit means the agent may have executed and must never
    /// be started again.
    pub ephemeral_execution_begun: bool,
    /// The never-live mark of the `Create` entry. The fold sets it from `Create` and never
    /// changes it.
    pub never_live: bool,
    pub pending_durable_stream_cancellations: HashMap<
        (crate::model::durable_stream::StreamRecordReference, u64),
        Vec<crate::model::durable_stream::StreamConsumerCancelIntentRecord>,
    >,
    /// The invocations that started and have not settled.
    pub running: RunningInvocations,
    /// The waiters that registered on each invocation, until the agent records that it woke them.
    /// A registration recorded after a result position that the invocation results still hold is
    /// not added: the waiter learns the result from its registration.
    pub rpc_waiters: HashMap<InvocationId, Vec<RpcWaiter>>,
    /// The owner's open webhooks, and its closed or used webhooks with a queued delivery, by
    /// number.
    pub webhooks: BTreeMap<u64, WebhookRecord>,
    /// The owner's open promises, by number.
    pub promises: BTreeMap<u64, PromiseRecord>,
    /// The webhook deliveries whose request is still queued or not yet buffered, by invocation.
    pub webhook_deliveries: BTreeMap<InvocationId, QueuedWebhookDelivery>,
    /// The webhooks and promises that finished most recently.
    pub finished_targets: FinishedTargets,
    /// The `PromiseCompleted` entry of the latest first send to a promise.
    pub latest_promise_send: Option<OplogIndex>,
    /// The number of the next webhook or promise of the owner. `None` once the owner has used
    /// the number `u64::MAX`: no number is ever given to a second webhook or promise.
    pub next_webhook_or_promise_number: Option<u64>,
    /// The first committed request of each invocation or entity body. An invocation leaves the
    /// map when it is withdrawn, settles, or ends without settlement. An entity body leaves at
    /// the terminal of its own Start, independently of its enclosing invocation.
    pub cancel_requests: HashMap<InvocationCancelScope, OplogIndex>,
    /// The last invocation cancelled again while it was neither pending nor running. A rejection
    /// `Error` that follows it in a later fold does not replace its earlier cancellation.
    pub withdrawn_again: Option<InvocationId>,
    pub component_revision: ComponentRevision,
    pub component_size: u64,
    pub total_linear_memory_size: u64,
    pub owned_resources: HashMap<AgentResourceId, AgentResourceDescription>,
    pub oplog_idx: OplogIndex,
    /// The index of the latest entry other than `AgentInvocationSettled`, `RpcWaiterRegistered` and
    /// `RpcWaitersWoken`. A settlement only marks the end of the background work that follows a
    /// recorded result, and the waiter entries record other agents' waits, so the agent state stays
    /// at this index. Read-only HTTP validators name it.
    pub state_oplog_idx: OplogIndex,
    pub active_plugins: HashSet<PluginInstallationId>,
    pub oplog_processor_checkpoints: HashMap<PluginInstallationId, OplogProcessorCheckpointState>,
    pub revoked_cards: HashSet<CardId>,
    pub deleted_regions: DeletedRegions,
    /// Historical component revision used for replay metadata at the recovery baseline.
    /// Initially the `Create` revision; successful manual snapshot updates set it to their target
    /// revision, and successful snapshot-assisted automatic updates set it to their source revision.
    /// Automatic updates without snapshot assistance leave it unchanged.
    pub component_revision_for_replay: ComponentRevision,
    /// Oplog index that established the active component revision (`Create` or the latest
    /// surviving `SuccessfulUpdate`).
    pub component_revision_start_index: OplogIndex,
    /// Semantic retry policy state per `retry_from` oplog index.
    pub current_retry_state: HashMap<OplogIndex, RetryPolicyState>,
    /// The backoff deadline of each host call that waits for an in-function retry, keyed by the
    /// call's `Start` index until its terminal. Repair of the incomplete call waits until this
    /// time, so a restart does not shorten its backoff.
    pub current_retry_at: HashMap<OplogIndex, Timestamp>,
    /// Mandatory recovery snapshot established by a successful update. Agent will call
    /// load_snapshot on this payload before starting replay.
    pub authoritative_snapshot: Option<AuthoritativeSnapshot>,
    /// The last automatic snapshot entry. Its index is after the index of `authoritative_snapshot`.
    /// A start that selects it calls load_snapshot on its payload before it starts the replay. If
    /// the load_snapshot fails, the start rejects this entry and tries
    /// `previous_usable_automatic_snapshot`, then `authoritative_snapshot`, and a full replay only
    /// when there is no authoritative snapshot.
    pub last_automatic_snapshot: Option<AutomaticSnapshot>,
    /// The newest automatic snapshot entry before the last one that was usable when the entry
    /// after it came: an entry with a confirmed filesystem snapshot, or an entry without a
    /// filesystem snapshot name. A new entry moves a usable last entry here, also when it reuses
    /// the filesystem snapshot name of that entry, because each entry has its own application
    /// snapshot. A start uses this entry when the last automatic snapshot entry is not usable, or
    /// when the last entry does not load or restore. A successful update clears it together with
    /// the last automatic snapshot entry.
    pub previous_usable_automatic_snapshot: Option<UsableAutomaticSnapshot>,
    /// The last committed replacement of periodic snapshot rejections and its incarnation.
    pub rejected_periodic_snapshots: Option<(AgentFingerprint, Vec<OplogIndex>)>,
    /// Completed external invocations since the last written `Snapshot` entry, including
    /// constructors, returned method errors and pre-execution rejections. Traps, entity-body
    /// failures and rejections after a user cancellation do not count.
    pub invocations_since_snapshot: u64,
    /// The agent mode the worker was created with. Decided at create time and persisted in the
    /// `Create` oplog entry; immutable for the life of the worker. `#[transient]`: it is not part
    /// of the serialized record (it is persisted separately) and defaults to `Durable` on
    /// deserialization, so readers must restore it from its own source.
    #[transient(AgentMode::Durable)]
    pub agent_mode: AgentMode,
}

impl Default for AgentStatusRecord {
    fn default() -> Self {
        AgentStatusRecord {
            history: WorkerHistory::default(),
            agent_id: None,
            status: AgentStatus::Idle,
            last_error_kind: None,
            terminal_failure_at: None,
            terminal_failure_index: None,
            suspend_index: None,
            skipped_regions: DeletedRegions::new(),
            overridden_retry_config: None,
            pending_invocations: PendingInvocations::default(),
            pending_card_events: Vec::new(),
            pending_updates: VecDeque::new(),
            failed_updates: Vec::new(),
            successful_updates: Vec::new(),
            component_revision_switches: Vec::new(),
            invocation_results: InvocationResultMembership::default(),
            received_card_transfers: ReceivedCardTransferIndex::default(),
            source_card_transfers: SourceCardTransferIndex::default(),
            secret_stand_ins: Vec::new(),
            tool_result_contracts: BTreeMap::new(),
            entity_replay_progress: EntityReplayProgress::default(),
            tool_creation_records: OrdMap::new(),
            resolved_names: super::ResolvedNameIndex::default(),
            durable_stream_sessions: DurableStreamSessionIndex::default(),
            awaited_rpc: crate::model::oplog::AwaitedRpcState::default(),
            export_fork_admissions: ExportForkAdmissions::default(),
            has_durable_stream_history: false,
            ephemeral_execution_begun: false,
            never_live: false,
            pending_durable_stream_cancellations: HashMap::new(),
            running: RunningInvocations::default(),
            rpc_waiters: HashMap::new(),
            webhooks: BTreeMap::new(),
            promises: BTreeMap::new(),
            webhook_deliveries: BTreeMap::new(),
            finished_targets: FinishedTargets::default(),
            latest_promise_send: None,
            next_webhook_or_promise_number: Some(0),
            cancel_requests: HashMap::new(),
            withdrawn_again: None,
            component_revision: ComponentRevision::INITIAL,
            component_size: 0,
            total_linear_memory_size: 0,
            owned_resources: HashMap::new(),
            oplog_idx: OplogIndex::default(),
            state_oplog_idx: OplogIndex::default(),
            active_plugins: HashSet::new(),
            oplog_processor_checkpoints: HashMap::new(),
            revoked_cards: HashSet::new(),
            deleted_regions: DeletedRegions::new(),
            component_revision_for_replay: ComponentRevision::INITIAL,
            component_revision_start_index: OplogIndex::INITIAL,
            current_retry_state: HashMap::new(),
            current_retry_at: HashMap::new(),
            authoritative_snapshot: None,
            last_automatic_snapshot: None,
            previous_usable_automatic_snapshot: None,
            rejected_periodic_snapshots: None,
            invocations_since_snapshot: 0,
            agent_mode: AgentMode::Durable,
        }
    }
}

/// The invocation or entity body whose guest code can observe a cancel request. The invocation
/// ID stays the enclosing invocation's ID; the entity Start distinguishes independent bodies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, BinaryCodec)]
pub struct InvocationCancelScope {
    pub invocation_id: InvocationId,
    pub entity_parent_start_index: Option<OplogIndex>,
}

impl From<InvocationId> for InvocationCancelScope {
    fn from(invocation_id: InvocationId) -> Self {
        Self {
            invocation_id,
            entity_parent_start_index: None,
        }
    }
}

/// Replay prerequisites strictly before an entity's terminal. Parentage follows durable call
/// nesting, never observational ownership. Later descendants cannot change a frozen boundary.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct EntityReplayBoundary {
    pub terminal_index: OplogIndex,
    pub last_required: Option<OplogIndex>,
    pub parent_entity: Option<OplogIndex>,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct OpenEntityReplayScope {
    pub last_required: Option<OplogIndex>,
    pub parent_entity: Option<OplogIndex>,
}

/// Incremental replay evidence at the enclosing status record's `oplog_idx`.
/// Routes include completed protocol parents while an enclosing entity is still open.
/// Persistent maps make status snapshots share unchanged history.
/// `completed` grows with the number of visible entity completions in the folded history,
/// not just the number of open entities. These frozen boundaries remain replay evidence after
/// scope retirement and must not be trimmed by age or invocation completion. Changes to skipped
/// or deleted regions invalidate affected fold baselines and require refolding visible history;
/// removing entries from `completed` alone cannot repair boundaries derived from hidden work.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EntityReplayProgress {
    pub completed: OrdMap<OplogIndex, EntityReplayBoundary>,
    pub open: OrdMap<OplogIndex, OpenEntityReplayScope>,
    pub routes: OrdMap<OplogIndex, OplogIndex>,
    /// Exact inverse of `routes`: `(enclosing entity, Start)`.
    pub route_members: OrdMap<(OplogIndex, OplogIndex), ()>,
    /// Retained entity-tree edges `(parent, child)`. Retirement removes an edge before
    /// visiting the child and stops at open children, which then own their own retirement.
    pub entity_children: OrdMap<(OplogIndex, OplogIndex), ()>,
}

impl BinarySerializer for EntityReplayProgress {
    fn serialize<Output: BinaryOutput>(
        &self,
        context: &mut SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        desert_rust::serialize_iterator(&mut self.completed.iter(), context)?;
        desert_rust::serialize_iterator(&mut self.open.iter(), context)?;
        desert_rust::serialize_iterator(&mut self.routes.iter(), context)?;
        desert_rust::serialize_iterator(&mut self.route_members.iter(), context)?;
        desert_rust::serialize_iterator(&mut self.entity_children.iter(), context)
    }
}

impl BinaryDeserializer for EntityReplayProgress {
    fn deserialize(context: &mut DeserializationContext<'_>) -> desert_rust::Result<Self> {
        Ok(Self {
            completed: desert_rust::deserialize_iterator::<(OplogIndex, EntityReplayBoundary)>(
                context,
            )
            .0
            .collect::<desert_rust::Result<_>>()?,
            open: desert_rust::deserialize_iterator::<(OplogIndex, OpenEntityReplayScope)>(context)
                .0
                .collect::<desert_rust::Result<_>>()?,
            routes: desert_rust::deserialize_iterator::<(OplogIndex, OplogIndex)>(context)
                .0
                .collect::<desert_rust::Result<_>>()?,
            route_members: desert_rust::deserialize_iterator::<((OplogIndex, OplogIndex), ())>(
                context,
            )
            .0
            .collect::<desert_rust::Result<_>>()?,
            entity_children: desert_rust::deserialize_iterator::<((OplogIndex, OplogIndex), ())>(
                context,
            )
            .0
            .collect::<desert_rust::Result<_>>()?,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, BinaryCodec)]
pub struct ExportForkAdmissions {
    pub owner_fingerprint: Option<AgentFingerprint>,
    pub reservations: HashMap<AgentId, ExportForkReservation>,
    pub session_counts: HashMap<String, u32>,
    pub updated_millis: u64,
    pub credit_millis: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
pub struct ExportForkReservation {
    pub oplog_index: OplogIndex,
    pub request_hash: Vec<u8>,
    pub session: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct DurableStreamSessionStatus {
    pub first_prepared: Option<OplogIndex>,
    pub prepared: Option<OplogIndex>,
    pub invocation_result: Option<OplogIndex>,
    pub invocation_ended: bool,
    pub finished: Option<OplogIndex>,
    pub session_key: Option<InvocationId>,
    pub prepared_attempt_id: Option<crate::model::durable_stream::AttemptId>,
    pub initial_attachment_epoch: Option<u64>,
    pub initial_attachment_attempt_id: Option<crate::model::durable_stream::AttemptId>,
    pub initial_pending_invocation_oplog_index: Option<OplogIndex>,
    /// The referenced pending invocation after its oplog index and idempotency key were verified.
    pub validated_initial_pending_invocation: Option<OplogIndex>,
    pub initial_request: Option<Arc<InvocationPayloadRef>>,
    pub attachment_epoch: Option<u64>,
    pub attachment_attempt_id: Option<crate::model::durable_stream::AttemptId>,
    pub attachment_attached: Option<bool>,
    pub lifecycle_error: Option<String>,
    pub tombstoned_slots: HashSet<String>,
    pub cancellation_requested: bool,
    pub public_session_id: Option<String>,
    pub route_scope: Option<String>,
    pub expiry_policy: crate::model::durable_stream::StreamSessionExpiryPolicy,
    pub expiry_deadline_millis: Option<u64>,
    pub expired: bool,
    pub export_fork_initialized: bool,
    pub export_source_invocation: Option<crate::model::durable_stream::StreamInvocationId>,
}

impl DurableStreamSessionStatus {
    /// The current attachment epoch of a session whose streams end with its connection, while one
    /// of them can still be open. Background work can use them after the invocation returned, until
    /// the session finishes. An invocation that ended before it was prepared never had a stream.
    pub fn connection_epoch(&self) -> Option<u64> {
        self.attachment_epoch.filter(|_| {
            self.expiry_policy
                == crate::model::durable_stream::StreamSessionExpiryPolicy::ConnectionBound
                && (self.prepared.is_some() || !self.invocation_ended)
                && self.finished.is_none()
                && self.lifecycle_error.is_none()
        })
    }

    fn invalidate_initial_attachment(&mut self) {
        self.lifecycle_error =
            Some("durable Attached record does not identify an ordered pending invocation".into());
    }

    pub fn validate_initial_attachment_reference(
        &mut self,
        attached_idx: OplogIndex,
        attached: &crate::model::durable_stream::StreamSessionAttachedRecord,
    ) -> bool {
        if self.lifecycle_error.is_some() {
            return false;
        }
        let valid = attached.format_version == 1
            && self
                .session_key
                .as_ref()
                .is_none_or(|key| key == &attached.session_key)
            && attached.pending_invocation_oplog_index.is_defined()
            && attached.pending_invocation_oplog_index < attached_idx;
        if !valid {
            self.invalidate_initial_attachment();
        }
        valid
    }

    pub fn apply_pending_invocation(
        &mut self,
        oplog_idx: OplogIndex,
        idempotency_key: &InvocationId,
    ) {
        if self.lifecycle_error.is_some()
            || self
                .session_key
                .as_ref()
                .is_some_and(|key| key != idempotency_key)
            || self.initial_attachment_epoch.is_some()
        {
            return;
        }
        if self.validated_initial_pending_invocation.is_some() {
            return;
        }
        self.session_key.get_or_insert(*idempotency_key);
        self.validated_initial_pending_invocation = Some(oplog_idx);
    }

    pub fn apply_pending_request(&mut self, index: OplogIndex, request: &InvocationPayloadRef) {
        self.apply_pending_invocation(index, &request.invocation_id);
        if self.validated_initial_pending_invocation == Some(index)
            && self.session_key == Some(request.invocation_id)
            && self.initial_request.is_none()
        {
            self.initial_request = Some(Arc::new(request.clone()));
        }
    }

    /// Start or cancellation consumes a queued request. Once attached, the request belongs
    /// to the session and remains evidence of its original acceptance.
    pub fn consume_pending_request(&mut self) {
        if self.initial_attachment_epoch.is_none() {
            self.validated_initial_pending_invocation = None;
            self.initial_request = None;
        }
    }

    pub fn apply_invocation_result(&mut self, index: OplogIndex, invocation_id: InvocationId) {
        if self.session_key == Some(invocation_id) {
            self.invocation_result.get_or_insert(index);
        }
    }

    pub fn apply_record(
        &mut self,
        oplog_idx: OplogIndex,
        record: &crate::model::durable_stream::StreamSessionRecord,
    ) {
        use crate::model::durable_stream::StreamSessionRecord;

        if let StreamSessionRecord::ForkCut(cut) = record {
            self.attachment_epoch = Some(cut.epoch_floor);
            self.attachment_attached = Some(false);
            if cut.revert.is_none() {
                // Concrete Prepared invocation identities remain valid continuations on an
                // ordinary fork. A target-only export identity is replaced on initialization.
                if self.first_prepared.is_none() {
                    self.public_session_id = None;
                    self.route_scope = None;
                }
                // The client of a connection-bound session cannot reach the fork either.
                if self.expiry_policy
                    != crate::model::durable_stream::StreamSessionExpiryPolicy::ConnectionBound
                {
                    self.expiry_policy =
                        crate::model::durable_stream::StreamSessionExpiryPolicy::None;
                }
                self.expiry_deadline_millis = None;
                self.expired = false;
            }
            return;
        }

        let local_record_key = match record {
            StreamSessionRecord::Prepared(v) => Some(&v.session_key),
            StreamSessionRecord::ExpiryRefreshed(v) => Some(&v.session_key),
            StreamSessionRecord::Expired(v) => Some(&v.session_key),
            StreamSessionRecord::ExportForkInitialized(v) => Some(&v.session_key),
            StreamSessionRecord::Attached(v) => Some(&v.session_key),
            StreamSessionRecord::ResumeAttempt(v) => Some(&v.session_key),
            StreamSessionRecord::Detached(v) => Some(&v.session_key),
            _ => None,
        };
        let relative_record_key = match record {
            StreamSessionRecord::RemoteResult(v) => Some(&v.session_key),
            StreamSessionRecord::Finished(v) => Some(&v.session_key),
            StreamSessionRecord::Tombstoned(v) => Some(&v.session_key),
            StreamSessionRecord::CancelRequested(v) => Some(&v.session_key),
            StreamSessionRecord::ConsumerCancelApplied(v) => Some(&v.intent.session_key),
            _ => None,
        };
        if let Some(record_key) = local_record_key {
            if self
                .session_key
                .as_ref()
                .is_some_and(|key| key != record_key)
            {
                return;
            }
            self.session_key.get_or_insert(*record_key);
        } else if let Some(record_key) = relative_record_key {
            let Some(key) = self.session_key.as_ref() else {
                return;
            };
            if !matches!(record_key,
                crate::model::durable_stream::StreamRegistrationInvocation::Local(local)
                    if local == key)
            {
                return;
            }
        } else {
            return;
        }
        if self.lifecycle_error.is_some() {
            return;
        }
        if !record.has_supported_format() {
            self.lifecycle_error =
                Some("unsupported or malformed durable Stream Session record version".into());
            return;
        }
        match record {
            StreamSessionRecord::Prepared(v) => {
                if self.prepared.is_some() {
                    self.lifecycle_error =
                        Some("durable Stream Session contains multiple Prepared records".into());
                } else {
                    self.first_prepared = Some(oplog_idx);
                    self.prepared = Some(oplog_idx);
                    self.prepared_attempt_id = Some(v.attempt.attempt_id);
                }
            }
            StreamSessionRecord::ExpiryRefreshed(v)
                if self.public_session_id.as_deref() == Some(&v.public_session_id)
                    && self.route_scope.as_deref() == Some(&v.route_scope)
                    && self.expiry_deadline_millis == Some(v.expected_deadline_millis)
                    && matches!(
                        self.expiry_policy,
                        crate::model::durable_stream::StreamSessionExpiryPolicy::Sliding { .. }
                    )
                    && !self.expired =>
            {
                self.expiry_deadline_millis = Some(v.deadline_millis);
            }
            StreamSessionRecord::Expired(v)
                if self.public_session_id.as_deref() == Some(&v.public_session_id)
                    && self.route_scope.as_deref() == Some(&v.route_scope)
                    && self.expiry_deadline_millis == Some(v.expected_deadline_millis)
                    && !self.expired =>
            {
                self.expired = true;
            }
            StreamSessionRecord::ExportForkInitialized(v) if self.public_session_id.is_none() => {
                self.public_session_id = Some(v.public_session_id.clone());
                self.route_scope = Some(v.route_scope.clone());
                self.expiry_policy = v.expiry_policy;
                self.expiry_deadline_millis = v.expiry_deadline_millis;
                self.expired = false;
                self.export_fork_initialized = true;
                self.export_source_invocation = Some(v.source_invocation.clone());
            }
            StreamSessionRecord::Attached(v) => {
                if self.initial_attachment_epoch.is_some() {
                    self.lifecycle_error =
                        Some("durable session contains a repeated initial attachment".into());
                } else if self.validate_initial_attachment_reference(oplog_idx, v) {
                    self.public_session_id = Some(v.acceptance.public_session_id.clone());
                    self.route_scope = v.acceptance.route_scope.clone();
                    self.expiry_policy = v.acceptance.expiry_policy;
                    self.expiry_deadline_millis = v.acceptance.expiry_deadline_millis;
                    self.initial_attachment_epoch = Some(v.epoch);
                    self.initial_attachment_attempt_id = Some(v.attempt_id);
                    self.initial_pending_invocation_oplog_index =
                        Some(v.pending_invocation_oplog_index);
                    if self.validated_initial_pending_invocation
                        == Some(v.pending_invocation_oplog_index)
                    {
                        self.attachment_epoch = Some(v.epoch);
                        self.attachment_attempt_id = Some(v.attempt_id);
                        self.attachment_attached = Some(true);
                    } else {
                        self.invalidate_initial_attachment();
                    }
                }
            }
            StreamSessionRecord::ResumeAttempt(v) => {
                let Some(epoch) = self.attachment_epoch else {
                    self.lifecycle_error =
                        Some("durable resume precedes initial attachment".into());
                    return;
                };
                if v.attempt.expected_epoch != epoch
                    || epoch.checked_add(1) != Some(v.accepted_epoch)
                {
                    self.lifecycle_error =
                        Some("durable resume contains an invalid epoch transition".into());
                } else {
                    self.attachment_epoch = Some(v.accepted_epoch);
                    self.attachment_attempt_id = Some(v.attempt.attempt_id);
                    self.attachment_attached = Some(true);
                }
            }
            StreamSessionRecord::Detached(v) => {
                match (self.attachment_epoch, self.attachment_attempt_id) {
                    (None, _) => {
                        self.lifecycle_error =
                            Some("durable detach precedes initial attachment".into())
                    }
                    (Some(epoch), Some(owner))
                        if epoch == v.epoch && owner == v.owner_attempt_id =>
                    {
                        self.attachment_attached = Some(false);
                    }
                    _ => {
                        self.lifecycle_error =
                            Some("durable detach does not match the current attachment".into())
                    }
                }
            }
            StreamSessionRecord::RemoteResult(_) => self.invocation_result = Some(oplog_idx),
            StreamSessionRecord::Finished(_) => {
                self.finished.get_or_insert(oplog_idx);
            }
            StreamSessionRecord::Tombstoned(v) => {
                self.tombstoned_slots.insert(v.slot.clone());
            }
            StreamSessionRecord::CancelRequested(_) => self.cancellation_requested = true,
            _ => {}
        };
    }
}

pub const DURABLE_STREAM_SESSION_RECENT_CAPACITY: usize = 128;

/// An oplog-derived index of unfinished sessions and a bounded set of recent completions.
/// Sessions keep the original pending request reference across attachment and preparation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DurableStreamSessionIndex {
    sessions: OrdMap<InvocationId, Arc<DurableStreamSessionStatus>>,
    /// True once this status has observed local session lifecycle history. A cache miss is therefore
    /// not evidence that an older, completed session never existed.
    has_history: bool,
}

impl DurableStreamSessionIndex {
    pub fn get(&self, key: &InvocationId) -> Option<&DurableStreamSessionStatus> {
        self.sessions.get(key).map(Arc::as_ref)
    }

    pub fn apply_oplog_entry(
        &mut self,
        index: OplogIndex,
        entry: &OplogEntry,
    ) -> Result<(), String> {
        use crate::model::oplog::OplogPayload;

        if let OplogEntry::AgentInvocationStarted { invocation_id, .. }
        | OplogEntry::CancelPendingInvocation { invocation_id, .. } = entry
            && let Some(mut status) = self.get(invocation_id).cloned()
        {
            status.consume_pending_request();
            self.insert(*invocation_id, status);
        }
        if let OplogEntry::PendingAgentInvocation { invocation_id, .. } = entry {
            if let Some(status) = self.get(invocation_id).cloned() {
                let mut status = status;
                if let Some(request) = InvocationPayloadRef::from_entry(entry) {
                    status.apply_pending_request(index, &request);
                }
                self.insert(*invocation_id, status);
            }
            return Ok(());
        }
        if let OplogEntry::AgentInvocationReturned { invocation_id, .. }
        | OplogEntry::AgentInvocationFinished { invocation_id, .. } = entry
        {
            if let Some(mut status) = self.get(invocation_id).cloned() {
                status.apply_invocation_result(index, *invocation_id);
                status.invocation_ended |=
                    matches!(entry, OplogEntry::AgentInvocationFinished { .. });
                self.insert(*invocation_id, status);
            }
            return Ok(());
        }
        if let OplogEntry::AgentInvocationFailed {
            invocation_id,
            entity_parent_start_index: None,
            ..
        }
        | OplogEntry::CancelPendingInvocation { invocation_id, .. }
        | OplogEntry::Error {
            invocation_id: Some(invocation_id),
            entity_parent_start_index: None,
            kind: crate::base_model::oplog::OplogErrorKind::Invocation,
            error: oplog::AgentError::InvalidRequest(_) | oplog::AgentError::PermissionDenied(_),
            ..
        } = entry
        {
            if let Some(mut status) = self.get(invocation_id).cloned() {
                status.invocation_ended = true;
                self.insert(*invocation_id, status);
            }
            return Ok(());
        }
        let OplogEntry::StreamSession { record, .. } = entry else {
            return Ok(());
        };
        let decoded;
        let record = match record {
            OplogPayload::Inline(record) => record.as_ref(),
            OplogPayload::SerializedInline {
                cached: Some(record),
                ..
            }
            | OplogPayload::External {
                cached: Some(record),
                ..
            } => record.as_ref(),
            OplogPayload::SerializedInline {
                bytes,
                cached: None,
            } => {
                decoded = crate::serialization::decode(bytes).map_err(|error| {
                    format!(
                        "failed to decode inline durable stream session record at oplog index {index}: {error}"
                    )
                })?;
                &decoded
            }
            OplogPayload::External { cached: None, .. } => {
                return Err("durable stream session record payload has not been loaded".into());
            }
        };
        self.apply_record(index, record);
        Ok(())
    }

    pub fn apply_record(
        &mut self,
        index: OplogIndex,
        record: &crate::model::durable_stream::StreamSessionRecord,
    ) {
        use crate::model::durable_stream::StreamSessionRecord;

        if matches!(record, StreamSessionRecord::ForkCut(_)) {
            let retained: Vec<_> = self
                .iter()
                .map(|(key, status)| (key, status.clone()))
                .collect();
            for (key, mut status) in retained {
                status.apply_record(index, record);
                self.insert(key, status);
            }
            return;
        }

        let Some(key) = record.local_session_key() else {
            return;
        };
        let mut status = match self.get(key) {
            Some(status) => status.clone(),
            None if matches!(
                record,
                StreamSessionRecord::Prepared(_) | StreamSessionRecord::ExportForkInitialized(_)
            ) =>
            {
                Default::default()
            }
            // Caller-side results have no local Prepared/Finished lifecycle.
            None => return,
        };
        status.apply_record(index, record);
        self.insert(*key, status);
    }

    pub fn insert(&mut self, key: InvocationId, status: DurableStreamSessionStatus) {
        self.has_history = true;
        let finished = status.finished.is_some();
        self.sessions.insert(key, Arc::new(status));
        if finished {
            self.trim_completed();
        }
    }

    pub fn has_history(&self) -> bool {
        self.has_history
    }

    fn trim_completed(&mut self) {
        let mut completed: Vec<_> = self
            .sessions
            .iter()
            .filter_map(|(key, status)| status.finished.map(|finished| (finished, *key)))
            .collect();
        if completed.len() > DURABLE_STREAM_SESSION_RECENT_CAPACITY {
            completed.sort_unstable();
            let excess = completed.len() - DURABLE_STREAM_SESSION_RECENT_CAPACITY;
            for (_, key) in completed.into_iter().take(excess) {
                self.sessions.remove(&key);
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (InvocationId, &DurableStreamSessionStatus)> {
        self.sessions
            .iter()
            .map(|(key, status)| (*key, status.as_ref()))
    }
}

impl BinarySerializer for DurableStreamSessionIndex {
    fn serialize<Output: BinaryOutput>(
        &self,
        context: &mut SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        BinarySerializer::serialize(&self.has_history, context)?;
        desert_rust::serialize_iterator(&mut self.sessions.iter(), context)
    }
}

impl BinaryDeserializer for DurableStreamSessionIndex {
    fn deserialize(context: &mut DeserializationContext<'_>) -> desert_rust::Result<Self> {
        let has_history = <bool as BinaryDeserializer>::deserialize(context)?;
        let entries = desert_rust::deserialize_iterator::<(
            InvocationId,
            Arc<DurableStreamSessionStatus>,
        )>(context)
        .0
        .collect::<desert_rust::Result<OrdMap<_, _>>>()?;
        Ok(Self {
            sessions: entries,
            has_history,
        })
    }
}

impl AgentStatusRecord {
    /// The status that the agent reports outside: `Sandboxed` for a never-live agent, and the
    /// folded `status` otherwise. The folded `status` never holds `Sandboxed`; control code
    /// decides by it, by `never_live` and by `pending_updates`.
    pub fn reported_status(&self) -> AgentStatus {
        if self.never_live {
            AgentStatus::Sandboxed
        } else {
            self.status
        }
    }

    /// The folded status underneath a reported `Sandboxed` status, and `None` otherwise.
    pub fn underlying_status(&self) -> Option<AgentStatus> {
        self.never_live.then_some(self.status)
    }

    /// Whether the invocation `key` started and has no result yet.
    pub fn is_executing(&self, key: &InvocationId) -> bool {
        self.running.is_executing(key)
    }

    /// Whether the invocation `key` ended for good: its result is recorded, and it neither runs
    /// nor settles. Only `true` is certain. A status that lags can miss an end, and once the
    /// result membership is indexed it keeps only the recent results exactly, so an end that
    /// later results evicted is missed too. A missed end keeps the invocation in an outgoing call
    /// tree, which is safe because an ended invocation never occupies the agent again.
    pub fn has_ended(&self, key: &InvocationId) -> bool {
        self.invocation_results.contains_key(key) && self.running.get(key).is_none()
    }

    /// Whether a start of the agent may run. A never-live agent runs only to replay its history
    /// for a pending update; every other agent may run.
    pub fn may_start(&self) -> bool {
        !self.never_live || !self.pending_updates.is_empty()
    }

    pub fn has_pending_work(&self, now: Timestamp) -> bool {
        self.pending_invocations
            .iter()
            .any(|pending| pending.is_due(now))
            || !self.pending_updates.is_empty()
    }

    /// Session completion is a durable obligation even before its first cancellation intent.
    pub fn has_pending_stream_session_completion(&self) -> bool {
        let owner_failed = self.status == AgentStatus::Exited
            || (self.status == AgentStatus::Failed
                && self.last_error_kind
                    != Some(crate::base_model::oplog::OplogErrorKind::Recovery));
        self.durable_stream_sessions.iter().any(|(_, session)| {
            session.prepared.is_some()
                && session.finished.is_none()
                && (session.invocation_ended || session.invocation_result.is_some() || owner_failed)
        })
    }

    /// Whether the input of a session can still end because its connection is lost. An executor
    /// that crashes schedules nothing for the connections it held, so its successor loads the
    /// agent to do so, also when the agent is suspended.
    pub fn has_connection_bound_input(&self) -> bool {
        self.durable_stream_sessions
            .iter()
            .any(|(_, session)| session.connection_epoch().is_some())
    }

    /// Whether a cancel request was recorded after the `Suspend` entry of a suspended agent. The
    /// agent delivers it only after a start.
    pub fn has_undelivered_cancel_request(&self) -> bool {
        self.suspend_index.is_some_and(|suspended_at| {
            self.cancel_requests
                .values()
                .any(|recorded_at| *recorded_at > suspended_at)
        })
    }

    /// Whether the agent has pending work that a recovery after a shard assignment starts it
    /// for. A suspended agent is started for a promise value sent or a cancel request recorded
    /// after its `Suspend` entry, because the start that either requested can be lost after the
    /// commit, and a revert records cancel requests without a start. A failed or
    /// exited agent is not started for a webhook delivery that it keeps. The delivery stays
    /// pending until the agent can run again, for example after a revert.
    pub fn has_pending_work_to_recover(&self, now: Timestamp) -> bool {
        if !matches!(self.status, AgentStatus::Failed | AgentStatus::Exited) {
            return self.has_pending_work(now)
                || self.has_undelivered_cancel_request()
                || self
                    .suspend_index
                    .is_some_and(|suspended_at| self.latest_promise_send > Some(suspended_at));
        }
        self.pending_invocations.iter().any(|pending| {
            pending.is_due(now)
                && !pending
                    .idempotency_key
                    .is_some_and(|key| self.webhook_deliveries.contains_key(&key))
        }) || !self.pending_updates.is_empty()
    }

    /// Whether an unloaded agent has work that only a start runs: pending work that a recovery
    /// starts it for (`has_pending_work_to_recover`), a pending update, or an invocation that is
    /// running or retrying. An `Interrupted` agent waits for a resume, and a never-live agent
    /// starts only for a pending update.
    pub fn needs_start(&self, now: Timestamp) -> bool {
        if self.never_live {
            return !self.pending_updates.is_empty();
        }
        self.status != AgentStatus::Interrupted
            && (matches!(self.status, AgentStatus::Running | AgentStatus::Retrying)
                || self.has_pending_work_to_recover(now))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct FailedUpdateRecord {
    pub timestamp: Timestamp,
    pub target_revision: ComponentRevision,
    pub details: Option<String>,
    pub pending_update: Option<PendingUpdateRef>,
    pub snapshot_assisted_details: Option<oplog::FailedSnapshotAssistedUpdateDetails>,
    /// Whether the failure is about the record that the update selected. `None` for any other
    /// failure.
    pub snapshot_fault: Option<oplog::SnapshotFault>,
    pub failure_class: oplog::UpdateFailureClass,
    pub divergence: Option<Box<oplog::ReplayDivergence>>,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct SuccessfulUpdateRecord {
    pub timestamp: Timestamp,
    pub target_revision: ComponentRevision,
    /// The index of the `SuccessfulUpdate` entry. It orders the update against other entries,
    /// which the timestamps of different executors cannot do.
    pub oplog_index: OplogIndex,
    /// The filesystem snapshot of the applied snapshot-based update. `None` for an automatic
    /// update, for an update without a filesystem capture, and when no pending update was in
    /// front of the queue.
    pub filesystem_snapshot: Option<FilesystemSnapshotName>,
    pub pending_update: Option<PendingUpdateRef>,
    pub snapshot_assisted_details: Option<oplog::SnapshotAssistedUpdateDetails>,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct AuthoritativeSnapshot {
    /// The `PendingUpdate` entry of a manual update, or the `Snapshot` entry of the record that a
    /// snapshot-assisted automatic update selected.
    pub index: OplogIndex,
    pub kind: AuthoritativeSnapshotKind,
    /// The bootstrap range that the successful update names: the entries of the durable calls
    /// that the target revision's core initializer claimed while the update instantiated it, its
    /// own block for a snapshot-based update and the selected record's block for a
    /// snapshot-assisted one.
    pub bootstrap: Option<OplogRegion>,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum AuthoritativeSnapshotKind {
    ManualUpdate,
    SnapshotAssistedAutomatic {
        /// The filesystem snapshot of the selected record, or `None` when it has no name.
        filesystem_snapshot: Option<FilesystemSnapshotName>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct OplogProcessorCheckpointState {
    pub target_agent_id: Option<AgentId>,
    pub confirmed_up_to: OplogIndex,
    pub sending_up_to: OplogIndex,
    pub last_batch_start: OplogIndex,
    pub delivery: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct PendingCardEventRef {
    pub timestamp: Timestamp,
    pub oplog_index: OplogIndex,
    pub entity_parent_start_index: Option<OplogIndex>,
    pub event: QueuedCardEvent,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum PendingUpdateKind {
    Automatic,
    SnapshotAssistedAutomatic(Box<AssistedSelection>),
    SnapshotBased {
        /// The filesystem snapshot that the executor captured with the application snapshot.
        /// `None` means that the executor made no filesystem capture.
        filesystem_snapshot: Option<FilesystemSnapshotName>,
    },
}

/// The record that a snapshot-assisted automatic update selected, and the source that it was
/// selected from.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct AssistedSelection {
    /// The index of the entry that started the source revision (`Create` or the last
    /// `SuccessfulUpdate`) when the record was selected.
    pub source_revision_start_index: OplogIndex,
    /// The selected record. Its `component_revision` is the source revision.
    pub snapshot: UsableAutomaticSnapshot,
}

impl PendingUpdateKind {
    /// The filesystem snapshot of the update, when it has one: the capture of a snapshot-based
    /// update, or the filesystem snapshot of the record that a snapshot-assisted automatic update
    /// selected.
    pub fn filesystem_snapshot(&self) -> Option<&FilesystemSnapshotName> {
        match self {
            Self::Automatic => None,
            Self::SnapshotAssistedAutomatic(selection) => {
                selection.snapshot.filesystem_snapshot.as_ref()
            }
            Self::SnapshotBased {
                filesystem_snapshot,
            } => filesystem_snapshot.as_ref(),
        }
    }

    /// The kind of the pending update that `description` describes.
    pub fn of(description: &oplog::UpdateDescription) -> Self {
        match description {
            oplog::UpdateDescription::Automatic { .. } => Self::Automatic,
            oplog::UpdateDescription::SnapshotAssistedAutomatic {
                source_revision_start_index,
                snapshot_index,
                snapshot_revision,
                filesystem_snapshot,
                snapshot_bootstrap,
                ..
            } => Self::SnapshotAssistedAutomatic(Box::new(AssistedSelection {
                source_revision_start_index: *source_revision_start_index,
                snapshot: UsableAutomaticSnapshot {
                    index: *snapshot_index,
                    component_revision: *snapshot_revision,
                    filesystem_snapshot: filesystem_snapshot.clone(),
                    bootstrap: snapshot_bootstrap.clone(),
                },
            })),
            oplog::UpdateDescription::SnapshotBased {
                filesystem_snapshot,
                ..
            } => Self::SnapshotBased {
                filesystem_snapshot: filesystem_snapshot.clone(),
            },
        }
    }
}

/// A lightweight reference to a pending update whose full description is stored in the oplog.
///
/// The complete [`UpdateDescription`](crate::model::oplog::UpdateDescription) (including any
/// snapshot payload) lives in the `PendingUpdate` oplog entry at `oplog_index`. The status
/// record only keeps the metadata needed to schedule the update; the snapshot payload is
/// hydrated from the oplog on demand when the update is applied.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct PendingUpdateRef {
    pub timestamp: Timestamp,
    /// Index of the `PendingUpdate` oplog entry holding the full description.
    pub oplog_index: OplogIndex,
    /// Durable admission identity returned to the caller. For manual updates this is the
    /// originating `PendingAgentInvocation` index. For automatic updates it identifies the first
    /// `PendingUpdate`, while `oplog_index` can identify the later strategy-selection entry.
    pub admission_index: OplogIndex,
    pub target_revision: ComponentRevision,
    pub kind: PendingUpdateKind,
}
