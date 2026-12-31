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

//! Execution state that belongs to one invocation of a Store, keyed by its [`InvocationKey`].
//!
//! Host code reads the state of the invocation it is attributed to (see [`super::attribution`]),
//! also after that invocation settled: a task can outlive its invocation, and still belongs to it.
//! Code that no invocation is attributed to, which is the invocation loop's own code, reads the
//! entry of the invocation the loop runs or last ran.
//!
//! An invocation's entry is open from its begin to its close, at its `AgentInvocationSettled`
//! or at a terminal that settles it. Closing keeps a record of the entry for the invocation's own
//! work until the last of that work ends, and folds the entry into the
//! [`InvocationKey::AgentLevel`] entry, which then holds the state of the invocation that closed
//! last for the loop and for the next invocation. The record has no authority of its own: the scope
//! cards of an invocation end with it ([`Invocations::authority`]).

use super::attribution::InvocationKey;
use super::cancel_delivery::CancelDelivery;
use super::durability::{ImportOrdinals, RetryPolicyScope};
use super::invocation_lifecycle::{InvocationData, InvocationLifecycle};
use super::stream_outcome::InvocationStreams;
use super::tail_work::TailWorkTracker;
use super::{InvocationStrictness, authority_snapshot_is_current_at};
use crate::model::InvocationContext;
use crate::services::card_interest::CardInterestContribution;
use crate::worker::owner_lane::OwnerInvocationId;
use golem_common::model::OwnedInvocationId;
use golem_common::model::agent::TypedAgentConfigEntry;
use golem_common::model::caller::Caller;
use golem_common::model::card::{CardId, EffectiveSurface, ScopeCard, StoredCard};
use golem_common::model::invocation_context::{InvocationContextSpan, SpanId, TraceId};
use golem_common::model::oplog::{OplogEntry, OplogIndex};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// The authority of one invocation: its scope card and the effective surface derived from
/// the agent's wallet and that card, with the cache state that says whether the surface is
/// current.
#[derive(Clone, Default)]
pub struct InvocationAuthority {
    scope: ScopeBinding,
    /// The validated root cards of the scope card.
    root_cards: BTreeMap<CardId, StoredCard>,
    /// The wallet handles the guest holds for cards of the scope, with the root cards each
    /// handle's card depends on. A handle whose roots stay live outlives a removed scope card.
    handles: HashMap<u32, Vec<CardId>>,
    /// The scope-card handles that `derive-scope` calls of the invocation reserved when the
    /// import was called, by reservation number, with the root cards each new card depends on.
    reservations: HashMap<u64, ReservedScopeHandle>,
    next_reservation: u64,
    /// The Store's interest in card events for the scope's roots.
    interest: Option<Arc<CardInterestContribution>>,
    /// The surface that authorizes the invocation's host calls.
    surface: EffectiveSurface,
    /// Once the final outcome is reached while the admitted scope card stays, the surface with
    /// that card, which authorizes the calls made before the final outcome (see
    /// [`AuthorityView`]).
    admitted_surface: Option<EffectiveSurface>,
    synchronization: Synchronization,
    /// The earliest expiry among the cards `surface` was derived from.
    next_expiration: Option<jiff::Timestamp>,
}

/// A scope-card handle that a `derive-scope` call reserved in its invocation's authority. The
/// reservation stays while the call runs, so that the handle is held at delivery only if no root
/// of the new card was revoked and the scope was not cleared or replaced in between. Dropping it
/// drops the reservation, as when the guest discards the call's result.
pub struct ScopeHandleReservation {
    number: u64,
    _alive: Arc<()>,
}

#[derive(Clone)]
struct ReservedScopeHandle {
    root_card_ids: Vec<CardId>,
    alive: std::sync::Weak<()>,
}

impl ReservedScopeHandle {
    fn stands(&self) -> bool {
        self.alive.strong_count() > 0
    }
}

/// Whether the scope card the invocation was admitted with bounds its calls.
#[derive(Clone, Default)]
enum ScopeBinding {
    /// The invocation has no scope card.
    #[default]
    Unscoped,
    /// The scope card bounds the invocation's calls.
    Bound(ScopeCard),
    /// The invocation's guest call ended, or its failure gave up: its calls have the agent's
    /// authority only. The card it was admitted with stays until the scope is replaced or
    /// cleared, or a root of the card is revoked. When the loop begins the next invocation from
    /// this entry, the card bounds the calls again and the surface is stale.
    FinalOutcome { admitted: Option<ScopeCard> },
}

impl ScopeBinding {
    fn card(&self) -> Option<&ScopeCard> {
        match self {
            Self::Unscoped => None,
            Self::Bound(card) => Some(card),
            Self::FinalOutcome { admitted } => admitted.as_ref(),
        }
    }

    /// The binding once its card is removed: a reached final outcome stays reached.
    fn without_card(&self) -> Self {
        match self {
            Self::Unscoped | Self::Bound(_) => Self::Unscoped,
            Self::FinalOutcome { .. } => Self::FinalOutcome { admitted: None },
        }
    }

    /// The card that the final outcome hides: the admitted card once the final outcome is
    /// reached.
    fn hidden_card(&self) -> Option<&ScopeCard> {
        match self {
            Self::FinalOutcome { admitted } => admitted.as_ref(),
            Self::Unscoped | Self::Bound(_) => None,
        }
    }
}

/// The authority of an invocation as the running host code sees it.
///
/// The invocation's final outcome hides its scope card from the calls the invocation makes after
/// it. A call made before it keeps the card while its own code continues after the final
/// outcome, so its decisions do not depend on when that code runs: the scope card and the
/// effective surface it reads are then the ones with the admitted card. Every other read is the
/// invocation's own.
#[derive(Clone, Copy)]
pub struct AuthorityView<'a> {
    authority: &'a InvocationAuthority,
    issued_before_final_outcome: bool,
}

impl<'a> AuthorityView<'a> {
    pub fn new(authority: &'a InvocationAuthority, issued_before_final_outcome: bool) -> Self {
        Self {
            authority,
            issued_before_final_outcome,
        }
    }

    fn sees_hidden_card(&self) -> bool {
        self.issued_before_final_outcome && self.authority.scope.hidden_card().is_some()
    }

    /// The scope card that bounds the calls of the running host code.
    pub fn bound_scope_card(&self) -> Option<&'a ScopeCard> {
        if self.sees_hidden_card() {
            self.authority.scope.hidden_card()
        } else {
            self.authority.bound_scope_card()
        }
    }

    /// The surface that authorizes the calls of the running host code.
    pub fn effective_surface(&self) -> &'a EffectiveSurface {
        match &self.authority.admitted_surface {
            Some(admitted) if self.sees_hidden_card() => admitted,
            _ => &self.authority.surface,
        }
    }

    /// The scope card that the invocation's final outcome hides from the running host code: the
    /// admitted card, for code of a call made after the final outcome. That code may neither
    /// lend the card nor derive from it.
    pub fn cut_off_scope_card(&self) -> Option<&'a ScopeCard> {
        if self.issued_before_final_outcome {
            None
        } else {
            self.authority.scope.hidden_card()
        }
    }

    /// The scope card installed for the invocation, whether or not this view hides it.
    pub fn admitted_scope_card(&self) -> Option<&'a ScopeCard> {
        self.authority.admitted_scope_card()
    }

    pub fn scope_root_cards(&self) -> &'a BTreeMap<CardId, StoredCard> {
        self.authority.scope_root_cards()
    }

    pub fn next_expiration(&self) -> Option<jiff::Timestamp> {
        self.authority.next_expiration()
    }

    pub fn synchronized_generation(&self) -> u64 {
        self.authority.synchronized_generation()
    }

    pub fn is_current_at(
        &self,
        authority_open: bool,
        published_generation: u64,
        now: jiff::Timestamp,
    ) -> bool {
        self.authority
            .is_current_at(authority_open, published_generation, now)
    }
}

/// Whether the surface is synchronized with the owner's authority.
#[derive(Clone, Copy)]
enum Synchronization {
    /// The surface must be synchronized again before it authorizes from the cache: what it is
    /// derived from changed, or card authority was closed when it was synchronized at
    /// `last_generation`.
    Stale { last_generation: u64 },
    /// The surface was synchronized at this published authority generation.
    Synchronized { generation: u64 },
}

impl Default for Synchronization {
    fn default() -> Self {
        Self::Stale { last_generation: 0 }
    }
}

/// What removing an invocation's scope card and handles removed.
pub struct ScopeRemoval {
    /// Whether the scope card was removed.
    pub card_removed: bool,
    /// The removed wallet handles, which the caller retires in the resource table.
    pub handles: HashSet<u32>,
}

impl InvocationAuthority {
    /// The scope card that bounds the invocation's calls: none once its final outcome is reached.
    pub fn bound_scope_card(&self) -> Option<&ScopeCard> {
        match &self.scope {
            ScopeBinding::Bound(card) => Some(card),
            ScopeBinding::Unscoped | ScopeBinding::FinalOutcome { .. } => None,
        }
    }

    /// The scope card the invocation was admitted with, also once its final outcome is reached.
    pub fn admitted_scope_card(&self) -> Option<&ScopeCard> {
        self.scope.card()
    }

    pub fn scope_root_cards(&self) -> &BTreeMap<CardId, StoredCard> {
        &self.root_cards
    }

    pub fn scope_interest(&self) -> Option<&Arc<CardInterestContribution>> {
        self.interest.as_ref()
    }

    pub fn next_expiration(&self) -> Option<jiff::Timestamp> {
        self.next_expiration
    }

    /// The published authority generation the surface was last synchronized at, also once it is
    /// stale.
    pub fn synchronized_generation(&self) -> u64 {
        match self.synchronization {
            Synchronization::Stale { last_generation } => last_generation,
            Synchronization::Synchronized { generation } => generation,
        }
    }

    /// Whether the cached surface authorizes at `now` without synchronizing again: it is
    /// synchronized at `published_generation`, card authority is open, and none of its cards
    /// expired.
    pub fn is_current_at(
        &self,
        authority_open: bool,
        published_generation: u64,
        now: jiff::Timestamp,
    ) -> bool {
        authority_snapshot_is_current_at(
            matches!(self.synchronization, Synchronization::Synchronized { .. }),
            authority_open,
            self.synchronized_generation(),
            published_generation,
            self.next_expiration,
            now,
        )
    }

    /// The scope card that the reached final outcome hides from the invocation's later calls.
    pub fn hidden_scope_card(&self) -> Option<&ScopeCard> {
        self.scope.hidden_card()
    }

    /// Replaces the surface with one the caller derived for the invocation.
    pub fn replace_surface(&mut self, surface: EffectiveSurface) {
        self.surface = surface;
    }

    /// Replaces the surface with the card that the reached final outcome hides, which the caller
    /// derived for the calls the invocation made before its final outcome.
    pub fn replace_admitted_surface(&mut self, admitted_surface: Option<EffectiveSurface>) {
        self.admitted_surface = admitted_surface;
    }

    pub fn set_next_expiration(&mut self, next_expiration: Option<jiff::Timestamp>) {
        self.next_expiration = next_expiration;
    }

    /// Marks the surface as synchronized with the owner's authority at `generation`.
    pub fn synchronize_at(&mut self, generation: u64) {
        self.synchronization = Synchronization::Synchronized { generation };
    }

    /// Marks the surface as stale, so the next authorization synchronizes it again.
    pub fn invalidate(&mut self) {
        self.synchronization = Synchronization::Stale {
            last_generation: self.synchronized_generation(),
        };
    }

    /// Installs the scope the invocation is admitted with, replacing the previous scope. Returns
    /// the previous scope's wallet handles.
    fn install_scope(&mut self, accepted: AcceptedScope) -> HashSet<u32> {
        let AcceptedScope {
            card,
            root_cards,
            interest,
        } = accepted;
        let previous = self.clear_scope();
        self.scope = card.map_or(ScopeBinding::Unscoped, ScopeBinding::Bound);
        self.root_cards = root_cards
            .into_iter()
            .map(|card| (card.card_id(), card))
            .collect();
        self.interest = interest;
        previous.handles
    }

    /// Removes the scope card with its root cards, the wallet handles and the card interest, and
    /// marks the surface as stale. A reached final outcome stays reached.
    pub fn clear_scope(&mut self) -> ScopeRemoval {
        self.invalidate();
        let card_removed = self.scope.card().is_some();
        self.scope = self.scope.without_card();
        if card_removed {
            self.root_cards.clear();
            self.admitted_surface = None;
        }
        self.interest = None;
        self.reservations.clear();
        ScopeRemoval {
            card_removed,
            handles: std::mem::take(&mut self.handles).into_keys().collect(),
        }
    }

    /// Removes the scope card if `revoked_card_ids` include one of its roots, and the wallet
    /// handles whose cards depend on one of them.
    pub fn remove_scope_for_revoked_roots(&mut self, revoked_card_ids: &[CardId]) -> ScopeRemoval {
        let card_removed = self.scope.card().is_some_and(|card| {
            card.root_card_ids
                .iter()
                .any(|root_id| revoked_card_ids.contains(root_id))
        });
        if card_removed {
            self.scope = self.scope.without_card();
            self.root_cards.clear();
            self.admitted_surface = None;
        }
        let handles = self
            .handles
            .iter()
            .filter(|(_, root_card_ids)| {
                root_card_ids
                    .iter()
                    .any(|root_id| revoked_card_ids.contains(root_id))
            })
            .map(|(rep, _)| *rep)
            .collect::<HashSet<_>>();
        self.handles.retain(|rep, _| !handles.contains(rep));
        self.reservations.retain(|_, reserved| {
            reserved.stands()
                && !reserved
                    .root_card_ids
                    .iter()
                    .any(|root_id| revoked_card_ids.contains(root_id))
        });
        ScopeRemoval {
            card_removed,
            handles,
        }
    }

    /// Replaces the scope's root cards with the live ones that replay or a liveness check found.
    pub fn replace_scope_root_cards(&mut self, root_cards: BTreeMap<CardId, StoredCard>) {
        self.root_cards = root_cards;
    }

    /// Replaces the card interest, for the scope an entity Store inherits.
    pub fn replace_scope_interest(&mut self, interest: Arc<CardInterestContribution>) {
        self.interest = Some(interest);
    }

    /// Records a wallet handle the guest holds for a card that depends on `root_card_ids`.
    pub fn hold_scope_handle(&mut self, rep: u32, root_card_ids: Vec<CardId>) {
        self.handles.insert(rep, root_card_ids);
    }

    /// Reserves the handle of a scope card that a `derive-scope` call derives from parents that
    /// depend on `root_card_ids`. A revocation of one of the roots, and a cleared or replaced
    /// scope, withdraw the reservation.
    pub fn reserve_scope_handle(&mut self, root_card_ids: Vec<CardId>) -> ScopeHandleReservation {
        self.reservations.retain(|_, reserved| reserved.stands());
        let number = self.next_reservation;
        self.next_reservation += 1;
        let alive = Arc::new(());
        self.reservations.insert(
            number,
            ReservedScopeHandle {
                root_card_ids,
                alive: Arc::downgrade(&alive),
            },
        );
        ScopeHandleReservation {
            number,
            _alive: alive,
        }
    }

    /// The root cards that the standing scope-handle reservations depend on.
    pub fn reserved_root_card_ids(&self) -> impl Iterator<Item = CardId> + '_ {
        self.reservations
            .values()
            .filter(|reserved| reserved.stands())
            .flat_map(|reserved| reserved.root_card_ids.iter().copied())
    }

    /// Takes the reservation of a scope-card handle at its delivery. Returns whether it still
    /// stands, so that the handle is held.
    pub fn take_scope_handle_reservation(&mut self, reservation: ScopeHandleReservation) -> bool {
        self.reservations.remove(&reservation.number).is_some()
    }

    /// Forgets a wallet handle the guest dropped or the host took back.
    pub fn forget_scope_handle(&mut self, rep: u32) {
        self.handles.remove(&rep);
    }
}

/// The scope an invocation was accepted with: its scope card, the validated root cards of that
/// card and the Store's interest in them.
#[derive(Default)]
pub struct AcceptedScope {
    pub card: Option<ScopeCard>,
    /// Empty for a recorded acceptance: replay and the next liveness check find the live ones.
    pub root_cards: Vec<StoredCard>,
    pub interest: Option<Arc<CardInterestContribution>>,
}

impl InvocationData for InvocationAuthority {
    type Accepted = AcceptedScope;
    /// The wallet handles of the previous scope, to retire in the resource table.
    type Replaced = HashSet<u32>;

    fn on_start(&mut self, accepted: AcceptedScope) -> HashSet<u32> {
        self.install_scope(accepted)
    }

    fn on_recovery(&mut self, accepted: AcceptedScope) -> HashSet<u32> {
        self.install_scope(accepted)
    }

    /// Hides the scope card from the invocation's later calls. The surface was derived with the
    /// card: it stays as the surface of the calls made before, until the caller derives both
    /// surfaces again.
    fn on_final_outcome(&mut self) {
        self.scope = match std::mem::take(&mut self.scope) {
            ScopeBinding::Unscoped => ScopeBinding::FinalOutcome { admitted: None },
            ScopeBinding::Bound(card) => {
                self.admitted_surface = Some(self.surface.clone());
                ScopeBinding::FinalOutcome {
                    admitted: Some(card),
                }
            }
            reached @ ScopeBinding::FinalOutcome { .. } => reached,
        };
    }

    /// Binds the admitted scope card again. The surface was derived without the card, so it is
    /// stale.
    fn on_next_invocation(&mut self) {
        self.scope = match std::mem::take(&mut self.scope) {
            ScopeBinding::FinalOutcome { admitted } => {
                self.invalidate();
                self.admitted_surface = None;
                admitted.map_or(ScopeBinding::Unscoped, ScopeBinding::Bound)
            }
            unchanged => unchanged,
        };
    }

    /// The scope card was lent to the source agent, so the copy has neither the card nor what
    /// depends on it: the root cards, the handles, the reservations, the card interest and the
    /// surfaces. The copy derives its surface from its own wallet.
    fn on_fork(&self) -> Self {
        Self {
            scope: self.scope.without_card(),
            ..Self::default()
        }
    }
}

#[derive(Clone)]
pub struct InvocationExecutionState {
    /// The `AgentInvocationStarted` index of a primary-Store invocation, once it is recorded.
    pub start_index: Option<OplogIndex>,
    /// The identity and the restriction of the running export call.
    pub call: CallIdentity,
    /// The spans of the invocation's invocation context.
    pub invocation_context: InvocationContext,
    /// The span that host calls of the invocation open their spans under.
    pub current_span_id: SpanId,
    /// Whether the invocation is a client's call of a read-only tool command. The end of such an
    /// invocation keeps the stored tool results.
    pub reads_with_tool: bool,
    /// Whether the invocation is an oplog-processor batch. The operator admits oplog-processor
    /// plugin calls when the plugin is installed, outside the per-agent permission-card model,
    /// so the batch's host calls skip the agent's permission checks. Set only while the
    /// executor-created `ProcessOplogEntries` call is dispatched.
    operator_authorized: bool,
    /// Installation config captured in the durable input of an oplog processor batch.
    processor_config: Vec<TypedAgentConfigEntry>,
    /// The fallback retry point: the index attached to an `Error` entry for a trap that happens
    /// outside any in-flight durable call. `begin_function`, transaction begin and the explicit
    /// HTTP and RPC retry-point writes maintain it, so it normally tracks the last persisted side
    /// effect or open scope `Start`. An in-flight durable call carries its own retry grouping in
    /// its call-owned `execution_scope` and in the semantic-trap error marker instead.
    pub retry_point: OplogIndex,
    /// The outgoing HTTP calls the invocation made live, checked against the plan's
    /// per-invocation limit.
    pub http_call_count: u64,
    /// The RPC calls the invocation made live, checked against the plan's per-invocation limit.
    pub rpc_call_count: u64,
    /// Zero-based ordinal of the next invocation-local scope card the invocation derives.
    pub scope_card_mint_ordinal: u64,
    /// Next tool invocation attempt ordinal in each durable parent namespace.
    pub tool_invocation_attempt_ordinals: HashMap<OwnerInvocationId, u64>,
    /// The tail work counted on the invocation: the activities of trackers obtained while the
    /// invocation was attributed. It is not carried to the next invocation.
    pub tail_work: TailWorkTracker,
    /// The retry policy scopes that a task of the invocation had open after its latest scope
    /// change. The retry decision for a guest trap, which names no task, uses them. They are not
    /// carried to the next invocation.
    pub trap_retry_scopes: Vec<RetryPolicyScope>,
    /// The authority of the invocation, with the lifecycle hooks that the invocation loop calls.
    pub authority: InvocationLifecycle<InvocationAuthority>,
    /// Whether the invocation recorded its result at the export's return, so that a failure of
    /// its background work is no longer the outcome of the invocation.
    pub result_recorded_at_return: bool,
    /// The open replay anchor of the invocation, when it replays, records its result at the
    /// export's return and drains its background work after it. The end of the drain closes it.
    pub open_replay_anchor: Option<OplogIndex>,
    /// The terminal that replay consumed when the invocation's export returned, or the failure
    /// of reading it. The result reader of the invocation takes it.
    pub replayed_terminal: Option<Result<(OplogIndex, OplogEntry), WorkerExecutorError>>,
    /// The ordinals of the invocation's guest import calls.
    pub import_ordinals: ImportOrdinals,
    /// The schema stream state of the invocation. It is not carried to the next invocation.
    streams: InvocationStreams,
    /// Whether the export call of the invocation runs: from the start of the call until the
    /// invocation loop ends it. The beginning of another invocation does not close the entry of
    /// an invocation in flight.
    in_flight: bool,
    /// The delivery of the invocation's cancel request to its guest code. Closing the entry
    /// closes it.
    cancel_delivery: Option<Arc<CancelDelivery>>,
    /// Whether outgoing HTTP requests of the invocation carry its trace context headers. Every
    /// invocation starts with the headers on.
    pub forward_trace_context_headers: bool,
    /// The identity of the export call that ended while the entry stays open. The loop's work
    /// after the call does not run as the call; the invocation's record gets the identity back at
    /// the close, for the tasks that the call left.
    ended_call: Option<Box<CallIdentity>>,
}

/// The identity and the restriction of an export call. The end of the call saves them as a unit
/// for the tasks that the call left.
#[derive(Clone)]
pub struct CallIdentity {
    /// The caller of the invocation's call, from the start of the call until the invocation
    /// finishes. The executor reads it through `invocation_caller`.
    pub caller: Option<Caller>,
    /// The tool that the running middleware layer wraps: the last layer of its call's plan.
    /// The layer's own calls carry its identity. It goes with the caller.
    pub middleware_wrapped_tool: Option<Box<golem_common::model::tool::CompiledToolBinding>>,
    /// The call-tree ancestry of the export call. It goes with the caller.
    pub ancestors: golem_common::base_model::InvocationAncestors,
    /// The ID of the export call, when it is an invocation with an invocation ID.
    pub invocation_id: Option<OwnedInvocationId>,
    /// Whether the invocation is restricted to read-only side effects. When `ReadOnly`,
    /// outgoing HTTP and RPC host calls are trapped before any oplog entry is written.
    pub strictness: InvocationStrictness,
    /// The agent method invoked under read-only strictness, reported in
    /// `AgentError::ReadOnlyViolation`.
    pub read_only_method_name: Option<String>,
}

impl Default for CallIdentity {
    fn default() -> Self {
        Self {
            caller: None,
            middleware_wrapped_tool: None,
            ancestors: golem_common::base_model::InvocationAncestors::default(),
            invocation_id: None,
            strictness: InvocationStrictness::Normal,
            read_only_method_name: None,
        }
    }
}

impl InvocationExecutionState {
    /// The delivery of the invocation's cancel request, while it is open.
    pub fn cancel_delivery(&self) -> Option<&Arc<CancelDelivery>> {
        self.cancel_delivery.as_ref()
    }

    pub fn set_cancel_delivery(&mut self, delivery: Option<CancelDelivery>) {
        self.cancel_delivery = delivery.map(Arc::new);
    }

    /// Closes the delivery of the invocation's cancel request. No marker follows.
    pub fn close_cancel_delivery(&mut self) {
        if let Some(delivery) = self.cancel_delivery.take() {
            delivery.close();
        }
    }

    /// Whether the operator authorizes the host calls of the invocation.
    pub fn operator_authorized(&self) -> bool {
        self.operator_authorized
    }

    /// Sets whether the operator authorizes the host calls of the invocation, for the duration
    /// of an oplog-processor batch.
    pub fn authorize_by_operator(&mut self, authorized: bool) {
        self.operator_authorized = authorized;
        if !authorized {
            self.processor_config.clear();
        }
    }

    pub(crate) fn set_processor_config(&mut self, config: Vec<TypedAgentConfigEntry>) {
        self.processor_config = config;
    }

    pub(crate) fn processor_config(&self) -> Option<&[TypedAgentConfigEntry]> {
        self.operator_authorized
            .then_some(self.processor_config.as_slice())
    }

    /// Ends the export call of the invocation: takes its caller, with the wrapped tool and the
    /// ancestry, and keeps what the invocation's record needs at the close.
    pub fn end_call(&mut self) {
        self.ended_call = Some(Box::new(self.call.clone()));
        self.set_caller(None);
    }

    /// The record that the invocation's own work reads once the entry closed. The loop keeps the
    /// replay state, and agent-level work owns the streams that settle later. The context leaves
    /// out the `resource_spans` that the current span does not descend from: the work that uses
    /// such a resource finds its span through [`Invocations::span`].
    fn closed_record(&self, resource_spans: &HashMap<SpanId, ResourceSpan>) -> Self {
        let mut record = Self {
            invocation_context: self
                .invocation_context
                .without_spans(&self.current_span_id, |span_id| {
                    resource_spans.contains_key(span_id)
                }),
            authority: InvocationLifecycle::default(),
            open_replay_anchor: None,
            replayed_terminal: None,
            streams: InvocationStreams::default(),
            ended_call: None,
            ..self.clone()
        };
        record.authorize_by_operator(false);
        if let Some(call) = self.ended_call.as_deref() {
            record.call = call.clone();
        }
        record
    }

    /// Ends the span `span_id` in the invocation's context. When it was the current span, its
    /// nearest open ancestor becomes the current one, or the root when none is open.
    pub fn end_span(&mut self, span_id: &SpanId) {
        let context = &mut self.invocation_context;
        let ended = context.finish_span(span_id);
        if &self.current_span_id == span_id {
            let parent = ended.and_then(|span| span.parent());
            self.current_span_id = std::iter::successors(parent, |span| span.parent())
                .find(|span| context.get(span.span_id()).is_ok())
                .map_or_else(
                    || context.root.span_id().clone(),
                    |span| span.span_id().clone(),
                );
        }
    }

    pub fn streams(&self) -> &InvocationStreams {
        &self.streams
    }

    pub fn streams_mut(&mut self) -> &mut InvocationStreams {
        &mut self.streams
    }
}

impl InvocationExecutionState {
    /// Installs the caller of the export call. Removing it also removes the tool that a running
    /// middleware layer wraps and the call-tree ancestry, so the agent-level entry that this
    /// entry becomes at its close never lists the invocation's ancestors.
    pub fn set_caller(&mut self, caller: Option<Caller>) {
        if caller.is_none() {
            self.call.middleware_wrapped_tool = None;
            self.call.ancestors = golem_common::base_model::InvocationAncestors::default();
        }
        self.call.caller = caller;
    }

    /// The ancestry that a call made by the running export call carries to its target: the
    /// export call's own ancestry, with `agent` and the export call's invocation added, without
    /// the invocations on `agent` that `ended` reports
    /// ([`golem_common::base_model::InvocationAncestors::outgoing`]). Work without an invocation
    /// ID, a snapshot save or load, adds the agent's own work.
    pub fn outgoing_ancestors(
        &self,
        agent: golem_common::model::AgentId,
        ended: impl Fn(&golem_common::model::InvocationId) -> bool,
    ) -> golem_common::base_model::InvocationAncestors {
        let own = match &self.call.invocation_id {
            Some(invocation_id) => {
                golem_common::base_model::AncestorInvocation::Invocation(invocation_id.id())
            }
            None => golem_common::base_model::AncestorInvocation::AgentWork,
        };
        self.call.ancestors.outgoing(agent, own, ended)
    }
}

impl Default for InvocationExecutionState {
    fn default() -> Self {
        let invocation_context = InvocationContext::new(None);
        let current_span_id = invocation_context.root.span_id().clone();
        Self {
            start_index: None,
            call: CallIdentity::default(),
            invocation_context,
            current_span_id,
            reads_with_tool: false,
            operator_authorized: false,
            processor_config: Vec::new(),
            retry_point: OplogIndex::INITIAL,
            http_call_count: 0,
            rpc_call_count: 0,
            scope_card_mint_ordinal: 0,
            tool_invocation_attempt_ordinals: HashMap::new(),
            tail_work: TailWorkTracker::default(),
            trap_retry_scopes: Vec::new(),
            authority: InvocationLifecycle::default(),
            result_recorded_at_return: false,
            open_replay_anchor: None,
            replayed_terminal: None,
            import_ordinals: ImportOrdinals::default(),
            streams: InvocationStreams::default(),
            in_flight: false,
            cancel_delivery: None,
            forward_trace_context_headers: true,
            ended_call: None,
        }
    }
}

/// The span of a guest resource, with the trace it was started in.
#[derive(Clone)]
struct ResourceSpan {
    span: Arc<InvocationContextSpan>,
    trace_id: TraceId,
    trace_states: Vec<String>,
}

pub struct Invocations {
    loop_key: InvocationKey,
    entries: HashMap<InvocationKey, InvocationExecutionState>,
    /// The records of the closed invocations whose work can still run.
    closed: HashMap<InvocationKey, InvocationExecutionState>,
    /// The closed invocations that left work which can change what tools read.
    late_writers: HashSet<InvocationKey>,
    /// The authority of the work of every closed invocation: the agent's own. The scope cards of
    /// an invocation end with it, so no scope card is ever installed here, and one authority
    /// serves all closed invocations.
    closed_authority: InvocationAuthority,
    /// The spans that a guest resource owns: RPC clients and spans of the context API. Any
    /// invocation can use the resource, also when another one created it.
    resource_spans: HashMap<SpanId, ResourceSpan>,
}

impl Default for Invocations {
    fn default() -> Self {
        Self {
            loop_key: InvocationKey::AgentLevel,
            entries: HashMap::from([(InvocationKey::AgentLevel, Default::default())]),
            closed: HashMap::new(),
            late_writers: HashSet::new(),
            closed_authority: InvocationAuthority::default(),
            resource_spans: HashMap::new(),
        }
    }
}

impl Invocations {
    /// The invocation the loop runs, or last ran.
    pub fn loop_key(&self) -> InvocationKey {
        self.loop_key
    }

    /// Begins the entry of the invocation the loop runs next. Every other open entry whose
    /// invocation is not in flight is closed first: such an invocation ended without a
    /// settlement that closed it, for example by a failure. The new entry starts from the
    /// agent-level entry, which holds the state of the invocation that closed last, until the
    /// loop sets the new invocation's own start index, context and caller. A new invocation
    /// starts with the normal strictness: the invocation that closed last can be read-only, and
    /// the end of its call does not reach the new entry. Beginning the loop's invocation again
    /// after it closed reopens its entry unchanged.
    pub fn begin(&mut self, key: InvocationKey) {
        if key == self.loop_key && self.entries.contains_key(&key) {
            return;
        }
        let reopening = key == self.loop_key;
        let ended = self
            .entries
            .iter()
            .filter(|(existing, entry)| {
                **existing != InvocationKey::AgentLevel && **existing != key && !entry.in_flight
            })
            .map(|(existing, _)| *existing)
            .collect::<Vec<_>>();
        for existing in ended {
            self.close(existing);
        }
        let closed = self.closed.remove(&key);
        self.loop_key = key;
        if key == InvocationKey::AgentLevel {
            return;
        }
        // The authority and the replay anchor move to the new entry: replay installs the scope
        // card and opens the anchor of an invocation before it begins it, and nothing reads them
        // in the agent-level entry while the invocation's entry is open.
        let agent_level = self
            .entries
            .get_mut(&InvocationKey::AgentLevel)
            .expect("the agent-level entry always exists");
        let authority = std::mem::take(&mut agent_level.authority);
        let open_replay_anchor = agent_level.open_replay_anchor.take();
        let mut entry = InvocationExecutionState {
            authority,
            open_replay_anchor,
            import_ordinals: agent_level.import_ordinals.detached(),
            ..agent_level.clone()
        };
        entry.in_flight = false;
        entry.ended_call = None;
        if reopening {
            entry.tail_work.reopen();
            // The invocation's own work counted on its record since the close.
            if let Some(closed) = closed {
                entry.import_ordinals = closed.import_ordinals.detached();
                entry.http_call_count = closed.http_call_count;
                entry.rpc_call_count = closed.rpc_call_count;
                entry.scope_card_mint_ordinal = closed.scope_card_mint_ordinal;
                entry.tool_invocation_attempt_ordinals = closed.tool_invocation_attempt_ordinals;
                entry.retry_point = entry.retry_point.max(closed.retry_point);
            }
        } else {
            entry.tail_work = TailWorkTracker::default();
            entry.authorize_by_operator(false);
            entry.call.strictness = InvocationStrictness::Normal;
            entry.call.read_only_method_name = None;
            entry.reads_with_tool = false;
            entry.trap_retry_scopes.clear();
            entry.authority.begin_next();
            entry.replayed_terminal = None;
            entry.streams = InvocationStreams::default();
            entry.close_cancel_delivery();
            entry.forward_trace_context_headers = true;
        }
        self.entries.insert(key, entry);
    }

    /// Closes the entry of `key`, at the invocation's `AgentInvocationSettled` or at a terminal
    /// that settles it. Its state becomes the agent-level entry: work of the loop and agent-level
    /// work that runs before the next invocation begins reads it there. Work still attributed to
    /// the closed invocation reads the invocation's record from now on, and has the agent's own
    /// authority ([`Self::authority`]).
    /// Its tail-work counter closes, so such work counts on the invocation that drives it, or on
    /// agent-level work. The schema producers of agent-level work stay in the agent-level entry
    /// until a settlement settles them.
    pub fn close(&mut self, key: InvocationKey) {
        if key == InvocationKey::AgentLevel {
            return;
        }
        if let Some(mut entry) = self.entries.remove(&key) {
            entry.tail_work.close();
            entry.in_flight = false;
            entry.close_cancel_delivery();
            self.closed
                .insert(key, entry.closed_record(&self.resource_spans));
            let agent_level = self
                .entries
                .get_mut(&InvocationKey::AgentLevel)
                .expect("the agent-level entry always exists");
            let previous = std::mem::replace(agent_level, entry);
            agent_level
                .streams
                .keep_agent_level_producers(previous.streams);
        }
    }

    /// Makes the open invocation `key` the one the loop acts on: the loop's own reads and writes
    /// of the loop's entry, and unattributed work, use its entry from now on. The loop focuses an
    /// invocation in flight before it records its result, drains its background work or ends its
    /// call.
    ///
    /// Returns whether the loop's entry now holds the state of `key`: its open entry, or the
    /// agent-level entry while `key` is the loop's invocation that closed. It is false when `key`
    /// closed and a newer invocation began, so the loop's entry is the newer invocation's.
    pub fn focus(&mut self, key: InvocationKey) -> bool {
        if self.is_open(key) {
            self.loop_key = key;
        }
        self.loop_key == key
    }

    /// Restores the loop's saved focus after inspecting another entry. The saved invocation
    /// may already be closed; restoring it must keep its folded agent-level fallback.
    pub fn restore_focus(&mut self, key: InvocationKey) {
        self.loop_key = key;
    }

    /// Makes the agent-level entry the one the loop acts on. Replay focuses it before it
    /// installs the scope card and opens the replay anchor of an invocation that begins while
    /// other invocations are in flight, so that their entries keep their own scope card and
    /// anchor; [`Self::begin`] then moves both to the new invocation's entry.
    pub fn focus_agent_level(&mut self) {
        self.loop_key = InvocationKey::AgentLevel;
    }

    /// Marks whether the export call of the open invocation `key` is in flight.
    pub fn set_in_flight(&mut self, key: InvocationKey, in_flight: bool) {
        if key == InvocationKey::AgentLevel {
            return;
        }
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.in_flight = in_flight;
        }
    }

    /// The open invocations that a failure of the agent stops, with their entries: those whose
    /// export calls are in flight, and the invocation the loop acts on, whose call ends with the
    /// failure before the failure is recorded.
    pub fn stopped_by_failure(
        &self,
    ) -> impl Iterator<Item = (InvocationKey, &InvocationExecutionState)> {
        self.entries
            .iter()
            .filter(|(key, entry)| {
                **key != InvocationKey::AgentLevel && (entry.in_flight || **key == self.loop_key)
            })
            .map(|(key, entry)| (*key, entry))
    }

    /// Records the final outcome of the invocations that a failure of the agent stops for good
    /// ([`Self::stopped_by_failure`]). Returns whether one of them had none yet.
    pub fn end_stopped_by_failure(&mut self) -> bool {
        let stopped: Vec<_> = self.stopped_by_failure().map(|(key, _)| key).collect();
        stopped.into_iter().fold(false, |ended, key| {
            let entry = self.entries.get_mut(&key).expect("the invocation is open");
            entry.authority.reach_final_outcome() || ended
        })
    }

    /// Whether an open invocation other than `key` is a writer: an invocation that is not
    /// restricted to read-only side effects. A read-only method keeps its strictness until its
    /// call ends, after its drain.
    pub fn writer_open_besides(&self, key: InvocationKey) -> bool {
        self.entries.iter().any(|(open, entry)| {
            *open != InvocationKey::AgentLevel
                && *open != key
                && entry.call.strictness != InvocationStrictness::ReadOnly
        })
    }

    /// Whether the entry of `key` is open.
    pub fn is_open(&self, key: InvocationKey) -> bool {
        key != InvocationKey::AgentLevel && self.entries.contains_key(&key)
    }

    /// The invocation that work belongs to: the one it is attributed to, or for unattributed work,
    /// which is the loop's own, the invocation the loop runs or last ran.
    pub fn key(&self, attributed: Option<InvocationKey>) -> InvocationKey {
        attributed.unwrap_or(self.loop_key)
    }

    /// Whether `attributed` is an invocation whose entry closed.
    pub fn is_closed(&self, attributed: Option<InvocationKey>) -> bool {
        attributed.is_some_and(|key| key != InvocationKey::AgentLevel && !self.is_open(key))
    }

    /// Whether work of the invocation `id` can still run in this Store: its entry is open, or it
    /// closed and its late work has not all ended.
    pub fn may_run(&self, id: golem_common::model::InvocationId) -> bool {
        let key = InvocationKey::Invocation(id);
        self.is_open(key) || self.closed.contains_key(&key)
    }

    /// The record of `key` when it is a closed invocation whose work can still run.
    pub fn closed(&self, key: InvocationKey) -> Option<&InvocationExecutionState> {
        self.closed.get(&key).filter(|_| !self.is_open(key))
    }

    /// The anchor and the import ordinals of `attributed` when it is a closed invocation: its guest
    /// calls continue its own numbering.
    pub fn closed_numbering(
        &self,
        attributed: Option<InvocationKey>,
    ) -> Option<(OplogIndex, &ImportOrdinals)> {
        let closed = self.closed(attributed?)?;
        let anchor = closed
            .start_index
            .filter(|index| *index != OplogIndex::NONE)?;
        Some((anchor, &closed.import_ordinals))
    }

    /// The authority of `attributed`: that of its entry, or the agent's own for the work of an
    /// invocation whose entry closed, whichever invocation the loop runs.
    pub fn authority(&self, attributed: Option<InvocationKey>) -> &InvocationAuthority {
        if self.is_closed(attributed) {
            &self.closed_authority
        } else {
            &self.get(attributed).authority
        }
    }

    pub fn authority_mut(&mut self, attributed: Option<InvocationKey>) -> &mut InvocationAuthority {
        if self.is_closed(attributed) {
            &mut self.closed_authority
        } else {
            &mut self.get_mut(attributed).authority
        }
    }

    /// Every authority, for reads and changes of what they all derive from the agent's wallet.
    pub fn authorities(&self) -> impl Iterator<Item = &InvocationAuthority> {
        self.entries
            .values()
            .map(|entry| &*entry.authority)
            .chain(std::iter::once(&self.closed_authority))
    }

    /// Every authority, in the order of [`Self::authorities`].
    pub fn authorities_mut(&mut self) -> impl Iterator<Item = &mut InvocationAuthority> {
        self.entries
            .values_mut()
            .map(|entry| &mut *entry.authority)
            .chain(std::iter::once(&mut self.closed_authority))
    }

    /// Keeps the span that a new guest resource of `attributed` owns, for its use by other
    /// invocations.
    pub fn keep_resource_span(&mut self, attributed: Option<InvocationKey>, span_id: &SpanId) {
        let context = &self.get(attributed).invocation_context;
        if let (Ok(span), Some((trace_id, trace_states))) =
            (context.get(span_id), context.span_origin(span_id))
        {
            self.resource_spans.insert(
                span_id.clone(),
                ResourceSpan {
                    span,
                    trace_id,
                    trace_states,
                },
            );
        }
    }

    /// The span that a guest resource owns, with the trace that it started in.
    pub fn resource_span(
        &self,
        span_id: &SpanId,
    ) -> Option<(&Arc<InvocationContextSpan>, &TraceId, &[String])> {
        self.resource_spans
            .get(span_id)
            .map(|kept| (&kept.span, &kept.trace_id, kept.trace_states.as_slice()))
    }

    /// Keeps `span` as the span of a guest resource that an image restore recreated, as
    /// [`Self::keep_resource_span`] kept it when the resource was created.
    pub fn keep_restored_resource_span(
        &mut self,
        span: Arc<InvocationContextSpan>,
        trace_id: TraceId,
        trace_states: Vec<String>,
    ) {
        self.resource_spans.insert(
            span.span_id().clone(),
            ResourceSpan {
                span,
                trace_id,
                trace_states,
            },
        );
    }

    /// The span `span_id` for the work of `attributed`: from its context, or the span of a guest
    /// resource that another invocation created. The lookup does not add the span to the context,
    /// so parked invocations do not collect the spans that they used.
    pub fn span(
        &self,
        attributed: Option<InvocationKey>,
        span_id: &SpanId,
    ) -> Result<Arc<InvocationContextSpan>, String> {
        let context = &self.get(attributed).invocation_context;
        context.get(span_id).or_else(|error| {
            self.resource_spans
                .get(span_id)
                .map(|kept| kept.span.clone())
                .ok_or(error)
        })
    }

    /// The trace that the span `span_id` was started in, found as in [`Self::span`].
    pub fn span_origin(
        &self,
        attributed: Option<InvocationKey>,
        span_id: &SpanId,
    ) -> Option<(TraceId, Vec<String>)> {
        let context = &self.get(attributed).invocation_context;
        context.span_origin(span_id).or_else(|| {
            self.resource_spans
                .get(span_id)
                .map(|kept| (kept.trace_id.clone(), kept.trace_states.clone()))
        })
    }

    /// Ends the span `span_id` in the context of every invocation. The task that ends a span can
    /// belong to another invocation than the one that started it.
    pub fn end_span(&mut self, span_id: &SpanId) {
        self.resource_spans.remove(span_id);
        for state in self.entries.values_mut().chain(self.closed.values_mut()) {
            state.end_span(span_id);
        }
    }

    /// Takes the ordinal of the next scope card that `attributed` derives. `None` once the
    /// ordinals are exhausted.
    pub fn take_scope_card_mint_ordinal(
        &mut self,
        attributed: Option<InvocationKey>,
    ) -> Option<u64> {
        let next = &mut self.get_mut(attributed).scope_card_mint_ordinal;
        let ordinal = *next;
        *next = ordinal.checked_add(1)?;
        Some(ordinal)
    }

    /// The invocation that owns what the guest calls of `attributed` open, such as custom
    /// durable invocations and their scopes: `attributed` while its state is kept. What an
    /// invocation without any work left open belongs to the invocation the loop runs, which cleans
    /// it up at its end.
    pub fn owner_key(&self, attributed: Option<InvocationKey>) -> InvocationKey {
        match attributed {
            Some(key) if self.entries.contains_key(&key) || self.closed.contains_key(&key) => key,
            _ => self.loop_key,
        }
    }

    /// Forgets the records of the closed invocations that `keep` does not keep: those whose work
    /// all ended, so that nothing can read them anymore. Returns whether one of them was marked by
    /// [`Self::mark_late_writer`].
    pub fn retain_closed(&mut self, keep: impl Fn(InvocationKey) -> bool) -> bool {
        self.closed.retain(|key, _| keep(*key));
        let late_writers = self.late_writers.len();
        self.late_writers
            .retain(|key| self.closed.contains_key(key));
        self.late_writers.len() < late_writers
    }

    /// Marks the closed invocation `key`, whose work can still run, unless the invocation is
    /// read-only or a client's call of a read-only tool command.
    pub fn mark_late_writer(&mut self, key: InvocationKey) {
        if self.closed.get(&key).is_some_and(|closed| {
            closed.call.strictness != InvocationStrictness::ReadOnly && !closed.reads_with_tool
        }) {
            self.late_writers.insert(key);
        }
    }

    /// The entry of the invocation the loop runs, or the agent-level entry once it closed.
    fn loop_entry_key(&self) -> InvocationKey {
        if self.entries.contains_key(&self.loop_key) {
            self.loop_key
        } else {
            InvocationKey::AgentLevel
        }
    }

    /// The state that work attributed to `attributed` reads: the open entry of its invocation, or
    /// the record of its closed invocation. Unattributed work reads the loop's entry. Work whose
    /// invocation is no longer known reads the agent-level entry, never the entry of the
    /// invocation the loop runs.
    pub fn get(&self, attributed: Option<InvocationKey>) -> &InvocationExecutionState {
        let key = attributed.unwrap_or_else(|| self.loop_entry_key());
        self.entries
            .get(&key)
            .or_else(|| self.closed.get(&key))
            .or_else(|| self.entries.get(&InvocationKey::AgentLevel))
            .expect("the agent-level entry always exists")
    }

    /// The state of [`Self::get`].
    pub fn get_mut(&mut self, attributed: Option<InvocationKey>) -> &mut InvocationExecutionState {
        let key = attributed.unwrap_or_else(|| self.loop_entry_key());
        if !self.entries.contains_key(&key)
            && let Some(closed) = self.closed.get_mut(&key)
        {
            return closed;
        }
        let key = if self.entries.contains_key(&key) {
            key
        } else {
            InvocationKey::AgentLevel
        };
        self.entries
            .get_mut(&key)
            .expect("the agent-level entry always exists")
    }

    /// The streams that work attributed to `attributed` opens. Those of a closed invocation are
    /// already settled, so its work opens agent-level streams.
    pub fn streams(&self, attributed: Option<InvocationKey>) -> &InvocationStreams {
        let attributed = if self.is_closed(attributed) {
            Some(InvocationKey::AgentLevel)
        } else {
            attributed
        };
        self.get(attributed).streams()
    }

    /// The streams of [`Self::streams`].
    pub fn streams_mut(&mut self, attributed: Option<InvocationKey>) -> &mut InvocationStreams {
        let attributed = if self.is_closed(attributed) {
            Some(InvocationKey::AgentLevel)
        } else {
            attributed
        };
        self.get_mut(attributed).streams_mut()
    }

    /// The fallback retry point of the work attributed to `attributed`. A trap names no
    /// invocation to the loop, so once the loop's invocation closed, the loop also looks at the
    /// retry point of the work which that invocation left.
    pub fn retry_point(&self, attributed: Option<InvocationKey>) -> OplogIndex {
        let own = self.get(attributed).retry_point;
        match (attributed, self.closed.get(&self.loop_key)) {
            (None, Some(closed)) => own.max(closed.retry_point),
            _ => own,
        }
    }

    /// The entry of exactly the `attributed` invocation, for state that the loop reads for the
    /// invocation: its open entry, or the agent-level entry while it holds the state of the loop's
    /// closed invocation. A replaced invocation has none, so its work never writes the entry of the
    /// invocation the loop runs.
    pub fn own_mut(
        &mut self,
        attributed: Option<InvocationKey>,
    ) -> Option<&mut InvocationExecutionState> {
        let attributed = attributed?;
        if attributed == self.loop_key && !self.entries.contains_key(&attributed) {
            return self.entries.get_mut(&InvocationKey::AgentLevel);
        }
        self.entries.get_mut(&attributed)
    }

    /// The entry of the loop's invocation, for the invocation loop's own code.
    pub fn loop_entry_mut(&mut self) -> &mut InvocationExecutionState {
        self.get_mut(None)
    }

    /// Settles with `result` the schema producers of the invocation the loop acts on, and those
    /// that agent-level work registered. A trap (`Err`) stops every invocation in flight, so it
    /// settles their producers too.
    pub fn settle_producers(&mut self, result: Result<(), String>) {
        let loop_key = self.loop_entry_key();
        let trapped = result.is_err();
        for (key, entry) in &mut self.entries {
            if *key == InvocationKey::AgentLevel || *key == loop_key || (trapped && entry.in_flight)
            {
                let producers = entry.streams.producers_mut();
                producers.settle(result.clone());
                producers.release();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use test_r::test;

    use super::*;
    use golem_common::model::InvocationId;

    fn invocation() -> InvocationKey {
        InvocationKey::Invocation(InvocationId(uuid::Uuid::new_v4()))
    }

    #[test]
    fn inspecting_another_invocation_restores_open_agent_level_and_closed_focus() {
        for previous_kind in 0..3 {
            let mut invocations = Invocations::default();
            let previous = invocation();
            let candidate = invocation();
            invocations.begin(previous);
            invocations.loop_entry_mut().retry_point = OplogIndex::from_u64(3);
            invocations.set_in_flight(previous, true);
            invocations.begin(candidate);
            invocations.loop_entry_mut().retry_point = OplogIndex::from_u64(7);
            invocations.focus(previous);
            match previous_kind {
                0 => {}
                1 => invocations.focus_agent_level(),
                _ => invocations.close(previous),
            }
            let saved = invocations.loop_key();
            let fallback = invocations.get(None).retry_point;
            invocations.focus(candidate);
            assert_eq!(invocations.get(None).retry_point, OplogIndex::from_u64(7));
            invocations.restore_focus(saved);
            assert_eq!(invocations.loop_key(), saved);
            assert_eq!(invocations.get(None).retry_point, fallback);
            assert_eq!(invocations.is_open(previous), previous_kind != 2);
            assert!(invocations.is_open(candidate));
        }
    }

    #[test]
    fn work_of_a_replaced_invocation_reads_the_entry_of_the_running_one() {
        let mut invocations = Invocations::default();
        let first = invocation();
        let second = invocation();

        invocations.begin(first);
        invocations.loop_entry_mut().start_index = Some(OplogIndex::from_u64(5));
        invocations.begin(second);

        // The second invocation inherits the anchor until its own start is recorded.
        assert_eq!(
            invocations.get(Some(second)).start_index,
            Some(OplogIndex::from_u64(5))
        );

        // Work of the replaced invocation still belongs to it.
        invocations.get_mut(Some(second)).start_index = Some(OplogIndex::from_u64(9));
        assert_eq!(invocations.key(Some(first)), first);
        assert_eq!(
            invocations.get(Some(first)).start_index,
            Some(OplogIndex::from_u64(5))
        );
        assert_eq!(invocations.key(None), second);

        // Agent-level work reads the agent-level entry, which holds the state of the invocation
        // that closed last, never the entry of the running one.
        assert_eq!(
            invocations.key(Some(InvocationKey::AgentLevel)),
            InvocationKey::AgentLevel
        );
        assert_eq!(
            invocations.get(Some(InvocationKey::AgentLevel)).start_index,
            Some(OplogIndex::from_u64(5))
        );

        // The loop's entry never stands for the replaced invocation.
        assert!(invocations.own_mut(Some(first)).is_none());
        assert!(invocations.own_mut(None).is_none());
        assert!(invocations.own_mut(Some(second)).is_some());

        // Once the loop runs no invocation, the agent-level entry starts from the last one.
        invocations.begin(InvocationKey::AgentLevel);
        assert_eq!(invocations.key(None), InvocationKey::AgentLevel);
        assert_eq!(
            invocations.get(None).start_index,
            Some(OplogIndex::from_u64(9))
        );
    }

    #[test]
    fn a_call_carries_the_callers_ancestry_without_its_agents_finished_invocations() {
        use golem_common::base_model::{AncestorInvocation, InvocationAncestors};
        use golem_common::model::{AgentFingerprint, AgentId, IdempotencyKey, OwnedInvocationId};

        let agent = AgentId::from_parts(1, 1);
        let upstream = AgentId::from_parts(1, 2);
        let upstream_call = AncestorInvocation::Invocation(InvocationId(uuid::Uuid::from_u128(7)));
        // The agent is already listed: an earlier invocation of it and its own work are up the
        // tree.
        let earlier = AncestorInvocation::Invocation(InvocationId(uuid::Uuid::from_u128(8)));
        let running = OwnedInvocationId::internal(
            agent,
            AgentFingerprint(uuid::Uuid::from_u128(9)),
            "run",
            &IdempotencyKey::from("running"),
        );
        let own = AncestorInvocation::Invocation(running.id());
        let mut state = InvocationExecutionState {
            call: CallIdentity {
                ancestors: [
                    (upstream, upstream_call),
                    (agent, earlier),
                    (agent, AncestorInvocation::AgentWork),
                ]
                .into_iter()
                .collect(),
                invocation_id: Some(running.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let map = |listed: &[(AgentId, AncestorInvocation)]| -> InvocationAncestors {
            listed.iter().copied().collect()
        };

        // The earlier invocation has not ended: the call lists it.
        assert_eq!(
            state.outgoing_ancestors(agent, |_| false),
            map(&[
                (upstream, upstream_call),
                (agent, earlier),
                (agent, AncestorInvocation::AgentWork),
                (agent, own),
            ])
        );
        // The earlier invocation ended: the call drops it. Agent work stays, and so does the
        // other agent's entry, although the check reports every invocation as ended.
        assert_eq!(
            state.outgoing_ancestors(agent, |_| true),
            map(&[
                (upstream, upstream_call),
                (agent, AncestorInvocation::AgentWork),
                (agent, own),
            ])
        );

        // Work without an invocation ID, a snapshot save or load, adds the agent's own work.
        state.call.invocation_id = None;
        state.call.ancestors = map(&[(upstream, upstream_call), (agent, earlier)]);
        assert_eq!(
            state.outgoing_ancestors(agent, |_| false),
            map(&[
                (upstream, upstream_call),
                (agent, earlier),
                (agent, AncestorInvocation::AgentWork),
            ])
        );
    }

    #[test]
    fn the_ancestry_stays_until_the_caller_is_removed_and_later_work_never_inherits_it() {
        use golem_common::base_model::{AncestorInvocation, InvocationAncestors};

        let mut invocations = Invocations::default();
        let first = invocation();
        let second = invocation();
        let ancestors: InvocationAncestors = [(
            golem_common::model::AgentId::from_parts(1, 2),
            AncestorInvocation::Invocation(InvocationId(uuid::Uuid::from_u128(3))),
        )]
        .into_iter()
        .collect();

        invocations.begin(first);
        let entry = invocations.loop_entry_mut();
        entry.set_caller(Some(Caller::anonymous()));
        entry.call.ancestors = ancestors.clone();

        // Background work of the invocation, attributed to it while it drains, reads the map.
        assert_eq!(invocations.get(Some(first)).call.ancestors, ancestors);

        invocations.loop_entry_mut().set_caller(None);
        assert!(invocations.get(Some(first)).call.ancestors.is_empty());
        invocations.close(first);

        assert!(
            invocations
                .get(Some(InvocationKey::AgentLevel))
                .call
                .ancestors
                .is_empty(),
            "agent-level work must not list the closed invocation's ancestors"
        );
        invocations.begin(second);
        assert!(
            invocations.get(Some(second)).call.ancestors.is_empty(),
            "a new invocation starts without the previous invocation's ancestors"
        );
    }

    #[test]
    fn work_of_a_closed_invocation_shares_no_state_with_the_loop_or_the_next_invocation() {
        let mut invocations = Invocations::default();
        let alice = invocation();
        let bob = invocation();

        invocations.begin(alice);
        let entry = invocations.loop_entry_mut();
        entry.retry_point = OplogIndex::from_u64(3);
        entry.http_call_count = 2;
        entry.forward_trace_context_headers = false;
        invocations.close(alice);

        // Before the next invocation begins, the loop's own state stays apart from Alice's work.
        invocations.get_mut(Some(alice)).http_call_count = 5;
        invocations.get_mut(Some(alice)).retry_point = OplogIndex::from_u64(6);
        assert_eq!(invocations.get(None).http_call_count, 2);
        assert_eq!(
            invocations.retry_point(None),
            OplogIndex::from_u64(6),
            "a trap of Alice's work names no invocation to the loop"
        );

        invocations.begin(bob);
        invocations.loop_entry_mut().http_call_count = 1;
        invocations.loop_entry_mut().retry_point = OplogIndex::from_u64(9);
        assert!(invocations.get(Some(bob)).forward_trace_context_headers);
        assert!(!invocations.get(Some(alice)).forward_trace_context_headers);
        assert_eq!(invocations.get(Some(alice)).http_call_count, 5);
        assert_eq!(
            [
                invocations.retry_point(Some(alice)),
                invocations.retry_point(Some(bob)),
                invocations.retry_point(None),
            ],
            [6, 9, 9].map(OplogIndex::from_u64)
        );
    }

    #[test]
    fn the_end_of_the_call_takes_its_identity_from_the_loop_but_not_from_its_tasks() {
        // The call of an invocation without streams ends after the invocation closed; the call of
        // one with streams ends before it.
        for closes_before_the_end in [true, false] {
            let mut invocations = Invocations::default();
            let alice = invocation();
            invocations.begin(alice);
            let entry = invocations.loop_entry_mut();
            entry.set_caller(Some(Caller::anonymous()));
            entry.call.strictness = InvocationStrictness::ReadOnly;
            entry.call.read_only_method_name = Some("total".to_string());

            if closes_before_the_end {
                invocations.close(alice);
            }
            let entry = invocations.own_mut(Some(alice)).unwrap();
            entry.end_call();
            entry.call.strictness = InvocationStrictness::Normal;
            entry.call.read_only_method_name = None;
            if !closes_before_the_end {
                invocations.close(alice);
            }

            let late = invocations.get(Some(alice));
            assert_eq!(late.call.caller, Some(Caller::anonymous()));
            assert_eq!(late.call.strictness, InvocationStrictness::ReadOnly);
            assert_eq!(late.call.read_only_method_name.as_deref(), Some("total"));
            assert_eq!(invocations.get(None).call.caller, None);
            assert_eq!(
                invocations.get(None).call.strictness,
                InvocationStrictness::Normal
            );
        }
    }

    #[test]
    fn reopening_the_loops_invocation_keeps_what_its_work_counted_since_the_close() {
        let mut invocations = Invocations::default();
        let alice = invocation();
        invocations.begin(alice);
        invocations.close(alice);
        let record = invocations.get_mut(Some(alice));
        record.rpc_call_count = 3;
        record.scope_card_mint_ordinal = 2;

        invocations.begin(alice);
        assert!(invocations.is_open(alice));
        let entry = invocations.get(Some(alice));
        assert_eq!(
            (entry.rpc_call_count, entry.scope_card_mint_ordinal),
            (3, 2)
        );
    }

    #[test]
    fn work_without_a_record_reads_agent_level_state_and_never_the_running_invocation() {
        let mut invocations = Invocations::default();
        let alice = invocation();
        let bob = invocation();
        invocations.begin(alice);
        invocations.close(alice);
        invocations.begin(bob);
        invocations.loop_entry_mut().rpc_call_count = 7;
        invocations.retain_closed(|_| false);

        assert_eq!(invocations.key(Some(alice)), alice);
        assert_eq!(invocations.get(Some(alice)).rpc_call_count, 0);
        invocations.get_mut(Some(alice)).rpc_call_count = 1;
        assert_eq!(invocations.get(Some(bob)).rpc_call_count, 7);
    }

    #[test]
    fn an_invocation_in_flight_stays_open_until_its_own_close() {
        let mut invocations = Invocations::default();
        let first = invocation();
        let second = invocation();
        let third = invocation();

        invocations.begin(first);
        invocations.loop_entry_mut().retry_point = OplogIndex::from_u64(3);
        invocations.set_in_flight(first, true);
        invocations.begin(second);
        invocations.loop_entry_mut().retry_point = OplogIndex::from_u64(7);

        // Work of the first invocation still reads and writes its own entry.
        assert!(invocations.is_open(first));
        assert_eq!(invocations.key(Some(first)), first);
        assert_eq!(
            invocations.get(Some(first)).retry_point,
            OplogIndex::from_u64(3)
        );
        assert!(invocations.own_mut(Some(first)).is_some());

        // The loop continues the first invocation through its own entry.
        invocations.focus(first);
        assert_eq!(invocations.get(None).retry_point, OplogIndex::from_u64(3));
        invocations.close(first);
        assert!(!invocations.is_open(first));
        assert!(invocations.is_open(second));
        assert_eq!(
            invocations.get(Some(second)).retry_point,
            OplogIndex::from_u64(7)
        );

        // An invocation that is not in flight and ended without a close closes at the next
        // beginning.
        invocations.focus(second);
        invocations.begin(third);
        assert!(!invocations.is_open(second));
        assert_eq!(invocations.get(None).retry_point, OplogIndex::from_u64(7));
    }

    #[test]
    fn the_late_end_of_a_replaced_invocation_cannot_focus_it() {
        let mut invocations = Invocations::default();
        let settled = invocation();
        let newer = invocation();

        invocations.begin(settled);
        assert!(invocations.focus(settled));
        invocations.close(settled);
        // Until a newer invocation begins, the loop's entry holds the closed invocation's state.
        assert!(invocations.focus(settled));

        invocations.begin(newer);
        invocations.loop_entry_mut().retry_point = OplogIndex::from_u64(7);
        // The end of the settled call comes late: its focus fails, and the loop's entry stays
        // the newer invocation's.
        assert!(!invocations.focus(settled));
        assert_eq!(invocations.key(None), newer);
        assert_eq!(invocations.get(None).retry_point, OplogIndex::from_u64(7));
    }

    /// A shared span ends for its creator, for an invocation that used it and for one that
    /// settled. A current span that is not the shared one stays, and a captured span is kept.
    #[test]
    fn a_span_ends_for_every_invocation_and_leaves_their_other_spans() {
        let mut invocations = Invocations::default();
        let (settled, creator, nested) = (invocation(), invocation(), invocation());
        let start = |state: &mut InvocationExecutionState| {
            let parent = state.current_span_id.clone();
            let span = state.invocation_context.start_span(&parent, None).unwrap();
            state.current_span_id = span.span_id().clone();
            span
        };

        invocations.begin(creator);
        invocations.set_in_flight(creator, true);
        let outer = start(invocations.get_mut(Some(creator)));
        let shared = start(invocations.get_mut(Some(creator)));
        for key in [settled, nested] {
            invocations.begin(key);
            invocations.set_in_flight(key, true);
            let state = invocations.get_mut(Some(key));
            state.invocation_context.add_span(outer.clone());
            state.invocation_context.add_span(shared.clone());
            state.current_span_id = shared.span_id().clone();
        }
        let child = start(invocations.get_mut(Some(nested)));
        invocations.close(settled);

        invocations.end_span(shared.span_id());
        for key in [settled, creator] {
            let state = invocations.get(Some(key));
            assert_eq!(&state.current_span_id, outer.span_id());
            assert!(state.invocation_context.get(shared.span_id()).is_err());
        }
        assert_eq!(
            &invocations.get(Some(nested)).current_span_id,
            child.span_id()
        );
        assert_eq!(shared.parent().unwrap().span_id(), outer.span_id());

        // The parent of the child has ended, so the next open ancestor becomes current.
        invocations.end_span(child.span_id());
        assert_eq!(
            &invocations.get(Some(nested)).current_span_id,
            outer.span_id()
        );
        invocations.end_span(outer.span_id());
        let state = invocations.get(Some(creator));
        assert_eq!(
            &state.current_span_id,
            state.invocation_context.root.span_id()
        );
    }

    /// Each settled invocation left a task and holds a span of its own. Its record keeps that
    /// span, which is current, and none of the others, also after a task used another span.
    #[test]
    fn a_closed_invocation_keeps_no_resource_span_of_another_one() {
        let mut invocations = Invocations::default();
        let held = [invocation(), invocation(), invocation()].map(|key| {
            invocations.begin(key);
            let state = invocations.get_mut(Some(key));
            let (context, root) = InvocationContext::from_stack(
                golem_common::model::invocation_context::InvocationContextStack::fresh(),
            )
            .unwrap();
            state.invocation_context.switch_to(context);
            let span = state.invocation_context.start_span(&root, None).unwrap();
            state.current_span_id = span.span_id().clone();
            invocations.keep_resource_span(Some(key), span.span_id());
            invocations.close(key);
            (key, root, span)
        });

        for (key, root, span) in &held {
            let state = invocations.closed(*key).unwrap();
            assert_eq!(&state.current_span_id, span.span_id());
            assert!(state.invocation_context.get(root).is_ok());
            for (_, _, other) in &held {
                assert_eq!(
                    state.invocation_context.get(other.span_id()).is_ok(),
                    other.span_id() == span.span_id()
                );
            }
        }

        let [(first, first_root, first_span), _, (_, _, last_span)] = &held;
        let used = invocations.span(Some(*first), last_span.span_id()).unwrap();
        assert_eq!(used.span_id(), last_span.span_id());
        let (used_trace, _) = invocations
            .span_origin(Some(*first), last_span.span_id())
            .unwrap();
        let context = &invocations.closed(*first).unwrap().invocation_context;
        assert_ne!(used_trace, context.trace_id);
        assert!(context.get(last_span.span_id()).is_err());

        invocations.end_span(first_span.span_id());
        let state = invocations.closed(*first).unwrap();
        assert_eq!(&state.current_span_id, first_root);
    }

    #[test]
    fn a_new_invocation_starts_with_the_normal_strictness_after_a_read_only_one_closed() {
        let mut invocations = Invocations::default();
        let read_only = invocation();
        let writer = invocation();

        invocations.begin(read_only);
        let entry = invocations.loop_entry_mut();
        entry.call.strictness = InvocationStrictness::ReadOnly;
        entry.call.read_only_method_name = Some("total".to_string());
        entry.reads_with_tool = true;
        invocations.close(read_only);

        // Reopening the closed invocation keeps its strictness.
        invocations.begin(read_only);
        assert_eq!(
            invocations.get(None).call.strictness,
            InvocationStrictness::ReadOnly
        );
        invocations.close(read_only);

        invocations.begin(writer);
        let entry = invocations.get(None);
        assert_eq!(entry.call.strictness, InvocationStrictness::Normal);
        assert_eq!(entry.call.read_only_method_name, None);
        assert!(!entry.reads_with_tool);
    }

    fn scope_card(root_card_ids: Vec<CardId>) -> ScopeCard {
        ScopeCard {
            scope_card_id: CardId(uuid::Uuid::from_u128(100)),
            root_card_ids,
            lower_positive: Vec::new(),
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
            expires_at: None,
        }
    }

    #[test]
    fn work_of_a_closed_invocation_never_has_the_scope_card_of_an_invocation() {
        let mut invocations = Invocations::default();
        let alice = invocation();
        let bob = invocation();
        let alices_card = scope_card(vec![CardId(uuid::Uuid::from_u128(1))]);
        let bobs_card = scope_card(vec![CardId(uuid::Uuid::from_u128(2))]);
        let install = |invocations: &mut Invocations, card: &ScopeCard| {
            let authority = &mut invocations.loop_entry_mut().authority;
            let _ = authority.start(AcceptedScope {
                card: Some(card.clone()),
                ..Default::default()
            });
        };
        let admitted = |invocations: &Invocations, key| {
            invocations
                .authority(Some(key))
                .admitted_scope_card()
                .cloned()
        };

        invocations.begin(alice);
        install(&mut invocations, &alices_card);
        assert_eq!(admitted(&invocations, alice), Some(alices_card));

        // The end of the call clears the card in the loop's entry only after the close.
        invocations.close(alice);
        assert_eq!(admitted(&invocations, alice), None);

        invocations.begin(bob);
        install(&mut invocations, &bobs_card);
        assert_eq!(admitted(&invocations, alice), None);
        assert_eq!(admitted(&invocations, bob), Some(bobs_card));

        // What late work synchronizes is not the state of the running invocation.
        invocations.authority_mut(Some(alice)).synchronize_at(4);
        assert_eq!(
            invocations.authority(Some(alice)).synchronized_generation(),
            4
        );
        assert_eq!(
            invocations.authority(Some(bob)).synchronized_generation(),
            0
        );

        // A change to the agent's wallet still reaches the late work.
        for authority in invocations.authorities_mut() {
            authority.invalidate();
            authority.replace_surface(surface_from(3));
        }
        let late = invocations.authority(Some(alice));
        assert!(!late.is_current_at(true, 4, jiff::Timestamp::now()));
        assert_eq!(
            AuthorityView::new(late, true).effective_surface(),
            &surface_from(3)
        );

        invocations.close(bob);
        assert_eq!(admitted(&invocations, alice), None);
        assert_eq!(admitted(&invocations, bob), None);
    }

    #[test]
    fn a_closed_invocation_keeps_its_strictness_and_mint_ordinals_until_its_tasks_exit() {
        let mut invocations = Invocations::default();
        let reader = invocation();
        let writer = invocation();

        invocations.begin(reader);
        let entry = invocations.loop_entry_mut();
        entry.start_index = Some(OplogIndex::from_u64(5));
        entry.call.strictness = InvocationStrictness::ReadOnly;
        entry.call.read_only_method_name = Some("total".to_string());
        entry.scope_card_mint_ordinal = 2;
        invocations.close(reader);
        // The end of the call leaves read-only mode in the loop's entry.
        invocations.loop_entry_mut().call.strictness = InvocationStrictness::Normal;

        invocations.begin(writer);
        invocations.loop_entry_mut().scope_card_mint_ordinal = 7;
        let closed = invocations.closed(reader).expect("the reader closed");
        assert_eq!(closed.call.strictness, InvocationStrictness::ReadOnly);
        assert_eq!(closed.call.read_only_method_name.as_deref(), Some("total"));
        assert!(invocations.closed(writer).is_none());

        let mut take = |key| invocations.take_scope_card_mint_ordinal(Some(key));
        assert_eq!(
            [take(reader), take(writer), take(reader), take(writer)],
            [Some(2), Some(7), Some(3), Some(8)]
        );

        invocations.retain_closed(|key| key != reader);
        assert!(invocations.closed(reader).is_none());
    }

    #[test]
    fn the_end_of_late_work_is_reported_once_and_only_if_its_invocation_could_write() {
        let mut invocations = Invocations::default();
        let mut leave_work = |setup: fn(&mut InvocationExecutionState)| {
            let key = invocation();
            invocations.begin(key);
            setup(invocations.loop_entry_mut());
            invocations.close(key);
            invocations.mark_late_writer(key);
            [
                invocations.retain_closed(|_| true),
                invocations.retain_closed(|_| false),
                invocations.retain_closed(|_| false),
            ]
        };

        assert_eq!(leave_work(|_| {}), [false, true, false]);
        assert_eq!(
            leave_work(|entry| entry.call.strictness = InvocationStrictness::ReadOnly),
            [false; 3]
        );
        assert_eq!(leave_work(|entry| entry.reads_with_tool = true), [false; 3]);
    }

    #[test]
    fn beginning_an_invocation_moves_the_agent_level_authority_into_it() {
        let mut invocations = Invocations::default();
        let first = invocation();
        let second = invocation();

        invocations
            .loop_entry_mut()
            .authority
            .hold_scope_handle(7, Vec::new());
        // Replay opens the anchor of an invocation before it begins it.
        invocations.loop_entry_mut().open_replay_anchor = Some(OplogIndex::from_u64(3));
        invocations.begin(first);
        assert_eq!(
            invocations.entries[&first].open_replay_anchor,
            Some(OplogIndex::from_u64(3))
        );
        assert_eq!(
            invocations.entries[&InvocationKey::AgentLevel].open_replay_anchor,
            None
        );
        assert!(
            invocations.entries[&InvocationKey::AgentLevel]
                .authority
                .handles
                .is_empty()
        );
        assert!(
            invocations.entries[&first]
                .authority
                .handles
                .contains_key(&7)
        );

        // The entity cycle: back to the agent level, then the next invocation.
        invocations.begin(InvocationKey::AgentLevel);
        assert!(
            invocations.entries[&InvocationKey::AgentLevel]
                .authority
                .handles
                .contains_key(&7)
        );
        invocations.begin(second);
        assert!(
            invocations.entries[&InvocationKey::AgentLevel]
                .authority
                .handles
                .is_empty(),
            "a finished invocation's scope handles stay only in the running invocation's entry"
        );
        assert!(
            invocations.entries[&second]
                .authority
                .handles
                .contains_key(&7)
        );
    }

    #[test]
    fn beginning_after_an_unscoped_final_outcome_makes_the_surface_stale() {
        let mut invocations = Invocations::default();
        invocations.begin(invocation());
        let authority = &mut invocations.loop_entry_mut().authority;
        authority.synchronize_at(4);
        authority.reach_final_outcome();
        let _ = authority.clear_scope();
        authority.synchronize_at(4);

        invocations.begin(invocation());
        let authority = &invocations.get(None).authority;
        assert!(authority.bound_scope_card().is_none());
        assert!(!authority.is_current_at(true, 4, jiff::Timestamp::now()));
    }

    /// A waits while B, the invocation the loop acts on, fails the agent for good. Both end, each
    /// once. C has settled its export call but is still open, so the failure does not stop it.
    #[test]
    fn a_failure_of_the_agent_ends_every_invocation_it_stops() {
        let mut invocations = Invocations::default();
        let [a, b, c] = [invocation(), invocation(), invocation()];
        for (key, card) in [(c, 3), (a, 1), (b, 2)] {
            invocations.focus_agent_level();
            invocations.begin(key);
            let _ = invocations.loop_entry_mut().authority.start(AcceptedScope {
                card: Some(scope_card(vec![CardId(uuid::Uuid::from_u128(card))])),
                ..Default::default()
            });
            invocations.set_in_flight(key, true);
        }
        invocations.set_in_flight(c, false);
        invocations.focus(b);
        let bound = |invocations: &Invocations| {
            [a, b, c].map(|key| {
                invocations.entries[&key]
                    .authority
                    .bound_scope_card()
                    .is_some()
            })
        };
        assert_eq!(bound(&invocations), [true, true, true]);

        assert!(invocations.end_stopped_by_failure());
        assert_eq!(bound(&invocations), [false, false, true]);
        assert!(!invocations.end_stopped_by_failure(), "each ends once");
    }

    #[test]
    fn beginning_after_the_final_outcome_binds_the_scope_card_again() {
        let mut invocations = Invocations::default();
        invocations.begin(invocation());
        let card = scope_card(vec![CardId(uuid::Uuid::from_u128(1))]);
        let authority = &mut invocations.loop_entry_mut().authority;
        let _ = authority.start(AcceptedScope {
            card: Some(card.clone()),
            ..Default::default()
        });
        authority.synchronize_at(4);
        authority.reach_final_outcome();
        assert!(authority.bound_scope_card().is_none());
        assert!(authority.admitted_scope_card().is_some());

        invocations.begin(invocation());
        let authority = &invocations.get(None).authority;
        assert_eq!(authority.bound_scope_card(), Some(&card));
        assert!(
            !authority.is_current_at(true, 4, jiff::Timestamp::now()),
            "the surface was derived without the card"
        );
        assert_eq!(authority.synchronized_generation(), 4);
    }

    fn surface_from(card_id: u128) -> EffectiveSurface {
        EffectiveSurface {
            source_card_ids: vec![CardId(uuid::Uuid::from_u128(card_id))],
            ..EffectiveSurface::default()
        }
    }

    #[test]
    fn the_final_outcome_hides_the_scope_card_only_from_later_calls() {
        let card = scope_card(vec![CardId(uuid::Uuid::from_u128(1))]);
        let with_card = surface_from(100);
        let without_card = surface_from(1);
        let mut authority = InvocationLifecycle::<InvocationAuthority>::default();
        let _ = authority.start(AcceptedScope {
            card: Some(card.clone()),
            ..Default::default()
        });
        authority.hold_scope_handle(7, vec![CardId(uuid::Uuid::from_u128(1))]);
        authority.replace_surface(with_card.clone());

        authority.reach_final_outcome();
        assert_eq!(authority.hidden_scope_card(), Some(&card));
        let later = AuthorityView::new(&authority, false);
        let earlier = AuthorityView::new(&authority, true);
        assert_eq!(later.bound_scope_card(), None);
        assert_eq!(earlier.bound_scope_card(), Some(&card));
        assert_eq!(later.cut_off_scope_card(), Some(&card));
        assert_eq!(earlier.cut_off_scope_card(), None);
        assert_eq!(
            later.admitted_scope_card(),
            Some(&card),
            "the card stays installed"
        );
        assert_eq!(
            earlier.effective_surface(),
            &with_card,
            "before the surfaces are derived again, earlier calls keep the surface with the card"
        );
        assert!(
            authority.handles.contains_key(&7),
            "a handle held before the final outcome stays"
        );

        authority.replace_surface(without_card.clone());
        authority.replace_admitted_surface(Some(with_card.clone()));
        assert_eq!(
            AuthorityView::new(&authority, false).effective_surface(),
            &without_card
        );
        assert_eq!(
            AuthorityView::new(&authority, true).effective_surface(),
            &with_card
        );

        let _ = authority.clear_scope();
        let earlier = AuthorityView::new(&authority, true);
        assert_eq!(earlier.bound_scope_card(), None);
        assert_eq!(earlier.effective_surface(), &without_card);
    }

    #[test]
    fn an_earlier_call_sees_the_current_scope_before_the_final_outcome() {
        let card = scope_card(vec![CardId(uuid::Uuid::from_u128(1))]);
        let mut authority = InvocationLifecycle::<InvocationAuthority>::default();
        let _ = authority.start(AcceptedScope {
            card: Some(card.clone()),
            ..Default::default()
        });
        authority.replace_surface(surface_from(100));
        authority.replace_admitted_surface(Some(surface_from(2)));

        let earlier = AuthorityView::new(&authority, true);
        assert_eq!(earlier.bound_scope_card(), Some(&card));
        assert_eq!(earlier.effective_surface(), &surface_from(100));
        assert_eq!(
            AuthorityView::new(&authority, false).cut_off_scope_card(),
            None,
            "nothing is cut off before the final outcome"
        );
    }

    #[test]
    fn an_unrelated_revocation_keeps_the_scope_and_its_handles() {
        let scope_root = CardId(uuid::Uuid::from_u128(1));
        let unrelated = CardId(uuid::Uuid::from_u128(2));
        let mut authority = InvocationLifecycle::<InvocationAuthority>::default();
        let _ = authority.start(AcceptedScope {
            card: Some(scope_card(vec![scope_root])),
            ..Default::default()
        });
        authority.hold_scope_handle(7, vec![scope_root]);

        let removal = authority.remove_scope_for_revoked_roots(&[unrelated]);
        assert!(!removal.card_removed);
        assert!(removal.handles.is_empty());
        assert!(authority.bound_scope_card().is_some());
        assert_eq!(authority.handles, HashMap::from([(7, vec![scope_root])]));
    }

    #[test]
    fn a_revoked_root_removes_the_scope_and_only_its_dependent_handles() {
        let revoked_root = CardId(uuid::Uuid::from_u128(1));
        let unrelated_root = CardId(uuid::Uuid::from_u128(2));
        let mut authority = InvocationLifecycle::<InvocationAuthority>::default();
        let _ = authority.start(AcceptedScope {
            card: Some(scope_card(vec![revoked_root])),
            ..Default::default()
        });
        authority.hold_scope_handle(7, vec![revoked_root]);
        authority.hold_scope_handle(11, vec![unrelated_root]);
        authority.hold_scope_handle(13, vec![revoked_root, unrelated_root]);

        let removal = authority.remove_scope_for_revoked_roots(&[revoked_root]);
        assert!(removal.card_removed);
        assert_eq!(removal.handles, HashSet::from([7, 13]));
        assert!(authority.admitted_scope_card().is_none());
        assert_eq!(
            authority.handles,
            HashMap::from([(11, vec![unrelated_root])])
        );
    }

    #[test]
    fn clearing_the_scope_removes_the_card_and_every_handle() {
        let mut authority = InvocationLifecycle::<InvocationAuthority>::default();
        let _ = authority.start(AcceptedScope {
            card: Some(scope_card(vec![CardId(uuid::Uuid::from_u128(1))])),
            ..Default::default()
        });
        authority.hold_scope_handle(7, vec![CardId(uuid::Uuid::from_u128(1))]);
        authority.hold_scope_handle(11, vec![CardId(uuid::Uuid::from_u128(2))]);
        authority.reach_final_outcome();

        let removal = authority.clear_scope();
        assert!(removal.card_removed, "a released card is removed too");
        assert_eq!(removal.handles, HashSet::from([7, 11]));
        assert!(authority.admitted_scope_card().is_none());
        assert!(authority.handles.is_empty());
    }

    #[test]
    fn a_scope_handle_reservation_stands_until_its_delivery_takes_it() {
        let root = CardId(uuid::Uuid::from_u128(1));
        let mut authority = InvocationLifecycle::<InvocationAuthority>::default();
        let _ = authority.start(AcceptedScope {
            card: Some(scope_card(vec![root])),
            ..Default::default()
        });
        let reservation = authority.reserve_scope_handle(vec![root]);
        let number = reservation.number;
        assert_eq!(
            authority.reserved_root_card_ids().collect::<Vec<_>>(),
            vec![root],
            "a standing reservation's roots are matched against revocations"
        );

        let removal = authority.remove_scope_for_revoked_roots(&[CardId(uuid::Uuid::from_u128(2))]);
        assert!(!removal.card_removed);
        assert!(
            authority.take_scope_handle_reservation(reservation),
            "an unrelated revocation keeps the reservation"
        );
        assert!(
            !authority.reservations.contains_key(&number),
            "the delivery takes the reservation"
        );
    }

    #[test]
    fn a_revoked_root_withdraws_only_the_reservations_that_depend_on_it() {
        let revoked_root = CardId(uuid::Uuid::from_u128(1));
        let unrelated_root = CardId(uuid::Uuid::from_u128(2));
        let mut authority = InvocationLifecycle::<InvocationAuthority>::default();
        let _ = authority.start(AcceptedScope {
            card: Some(scope_card(vec![revoked_root])),
            ..Default::default()
        });
        let dependent = authority.reserve_scope_handle(vec![revoked_root, unrelated_root]);
        let independent = authority.reserve_scope_handle(vec![unrelated_root]);

        let _ = authority.remove_scope_for_revoked_roots(&[revoked_root]);
        assert!(
            !authority.take_scope_handle_reservation(dependent),
            "a reservation whose card depends on a revoked root is withdrawn"
        );
        assert!(
            authority.take_scope_handle_reservation(independent),
            "a reservation whose roots stay live stands"
        );
    }

    #[test]
    fn a_cleared_or_replaced_scope_withdraws_every_reservation() {
        let root = CardId(uuid::Uuid::from_u128(1));
        let mut authority = InvocationLifecycle::<InvocationAuthority>::default();
        let _ = authority.start(AcceptedScope {
            card: Some(scope_card(vec![root])),
            ..Default::default()
        });
        let cleared = authority.reserve_scope_handle(vec![root]);
        let _ = authority.clear_scope();
        assert!(!authority.take_scope_handle_reservation(cleared));

        let _ = authority.start(AcceptedScope {
            card: Some(scope_card(vec![root])),
            ..Default::default()
        });
        let replaced = authority.reserve_scope_handle(vec![root]);
        let _ = authority.start(AcceptedScope {
            card: Some(scope_card(vec![root])),
            ..Default::default()
        });
        assert!(!authority.take_scope_handle_reservation(replaced));
    }

    #[test]
    fn a_dropped_reservation_is_removed_and_never_taken() {
        let root = CardId(uuid::Uuid::from_u128(1));
        let mut authority = InvocationLifecycle::<InvocationAuthority>::default();
        let _ = authority.start(AcceptedScope {
            card: Some(scope_card(vec![root])),
            ..Default::default()
        });
        let dropped = authority.reserve_scope_handle(vec![root]);
        let number = dropped.number;
        drop(dropped);
        assert_eq!(
            authority.reserved_root_card_ids().count(),
            0,
            "a dropped reservation's roots are not matched"
        );

        let kept = authority.reserve_scope_handle(vec![root]);
        assert!(
            !authority.reservations.contains_key(&number),
            "the next reservation removes a dropped one"
        );
        assert_ne!(kept.number, number, "a reservation number is never reused");
        assert!(authority.take_scope_handle_reservation(kept));
    }
}
