# Durable host functions

Rules for code under `durable_host/`. Mechanisms, timelines and crash matrices are in the
`understanding-durable-execution` skill.

## Execute, append, claim, observe are four different steps

Vocabulary: a durable call is a `Start` entry plus its *terminal* (`End` or `Cancelled`), both
identified by the `Start` index. A *claim* is the replay step that matches the host call the
guest is making now against the next recorded `Start` (`ReplayState::claim_start`,
`replay_state/cursor/`; the identity is a `StartClaim` from `replay_state/claims.rs`: function
name, owner, optional request payload). *Observe* is the guest reading the result.

- **Execute** a live effect only when the durable context reports live
  (`store_is_live` / `is_live()` on the `DurableWorkerCtx`), never because the replay cursor is
  exhausted. Cursor exhaustion is an observation. The primary Store is live only after
  `ReplayState::switch_to_live` has settled every `HistoricalReconstruction` fence and published
  the shared flag; an entity Store is live only after its own `PendingReplayToLive::finish_at` set
  `local_live_tail` (a `ReplayingCompleted` entity Store is never live).
- **Append** `Start` eagerly when a durable call begins and `End`/`Cancelled` when it terminates,
  through `begin_durable_function` / `end_durable_function` (`durability/`) and a
  `DurableCallSession` (`concurrent/call/`). A trap leaves `Start` incomplete
  (`abandon_for_trap`); never write `Cancelled` for a trap.
- **Start before the first `await`.** A guest can drop an accessor import at any `await`. Do not
  wait in the import's own future before `start_access*`, because the oplog then depends on host
  scheduling. Put a lookup for the permission check in `PermissionTargets::deferred`, or run the
  whole import in a retained Store task. `reserve_invocation_id_before_await` keeps the identity of
  the call; it does not protect its `Start`.
- **Claim** during replay by identity (`StartClaim`, optional request-payload match). Scan-ahead
  claiming exists only to route concurrent completions to the right awaiter; a `Start` that does
  not exist in history is a divergence error, not something to skip past. Actual protocol
  parents retain their own identities, including `<scope:transaction>` for RDBMS; generic
  batched scopes do not exist. A claim never falls back to a differently named sibling.
- **Observe**: the guest's consumption of a completion is recorded by `CompletionDelivered` /
  `CompletionDiscarded` as the tail operation of the host function
  (`supersede_prior_completion_delivery` hard-errors otherwise). This applies to accessor
  (concurrent) calls whose results reach the guest: replay releases each completion at its recorded boundary
  (`CompletionDelivery::AtMarker`). Live and replay release recorded async events only at a
  blocked wait, at most one event per block, through the consuming Store's
  `RuntimeStore::await_guest_blocked`. Non-blocking polls and yields do not admit events; a
  busy guest must ask through recorded synchronous host calls. A block during a synchronous
  call (an import that its caller lowered synchronously and that has not returned; Wasmtime
  reports it with `ImportHoldsCaller`) releases only that import's own work, its effect and
  its result (`GuestBlockWaiter::Import`): no other guest code runs before the call returns, so
  an event released to another task then would reach it at a point that the oplog does not
  record. A guest-facing accessor `End` without a marker is a
  crash-after-completion and is withheld until the natural replay tail (`AtReplayTail`), never
  re-executed and never delivered early. `CompletionDiscarded` means the *guest* dropped the
  completion unread; an armed token or terminal guard torn by Store unload or executor shutdown
  (`TeardownProbe`) must leave the `End` markerless, otherwise replay withholds a completion the
  guest never saw. The serialized direct path records no markers
  (`DurableCallSession::replay` rejects `CompletionDelivered` for a non-accessor call) and
  delivers at the host return.
- **Delivered hooks** (`OnDelivered`, `deliver_at_accessor_terminal_with_delivered`) run inside
  Wasmtime's event loop when the guest receives a completion. A hook must not touch the Store,
  block or panic (the executor builds with `panic = "abort"`), and may take only a lock that no
  holder keeps across a call into Wasmtime. Build the hook from the response, so live and replay
  run the same hook at the same delivery.
- **Host-internal results** retain durable Start/End and cancellation tracking, but create no
  guest-terminal observer, delivery token, delivery/discard marker, or replay-tail gate. Use
  `invoke_host_internal_access` with an outer call that owns cancellation until the host
  continuation finishes. A completed internal End returns its recorded result to the host.
  Never make a Store-holding operation wait for progress that requires that Store's event loop.

## Identity on the replay path

Any value replay must reproduce (idempotency keys, agent IDs, scope discriminators, span ids
that reach the guest) derives from oplog indices or recorded data — `derive_idempotency_key`,
`AgentId::allocated` (from the `Start` index), `AgentId::keyed` (from a recorded agent type),
`AgentId::ephemeral_invocation` (from the owner key). Fresh randomness or clock reads are
allowed only when appended and committed before the guest can observe them and read back on
replay (as `caller_attempt_id` does); unrecorded guest-observable randomness is a bug.
Scheduling is not recorded data either: a guest call of an invocation that already closed is
numbered under that invocation's anchor and ordinals (`numbering_root`), never under the
invocation the loop happens to run. Read an anchor that a guest call records or replays under
through `numbering_root`/`numbering_anchor`, not `invocation_anchor`.

## Repair is owned by the call's protocol

`DurableFunctionType` has four cases: `ReadLocal`, `WriteLocal`, `ReadRemote`, and `WriteRemote`.
Nesting is explicit in `Start.parent_start_index`. Top-level incomplete calls repair in place.
Ambient entity lineage preserves ordinary call-local repair, but never authorizes an explicit
protocol child. An explicit child requires its owner's `AccessClaimOptions::incomplete_repair_authorized_by_scope`
authorization for repair or typed loss; an unauthorized child reaching generic repair is an
invariant error naming the function and Start index. `ScopeReplayRecovery` retains protocol
recovery/readiness decisions. Generic scope wrappers do not record additional Starts or Ends.
RDBMS protocol state prevents statement in-function retry; function types do not encode
transaction membership. Preserve both inline and trap-path tests (`tests/in_function_retry/`).

Decide child authorization and protocol readiness before publishing live. Terminal refusal
abandons replay for failure (`authoritative_replay_failure`); it must not publish over sibling
history. A typed-loss `End` belongs to the original `Start`. Never rewind or discard another
task's history to make repair possible. HTTP without a safe resend reports
`http-response-incomplete`, RDBMS reports `resource-lost`, and TCP reports `connection-broken`
(P2 TCP reports `connection-reset`, because P2 has no `connection-broken` code).
UDP `ReadRemote` re-executes receive after rebind rather than manufacturing connection loss.

Preview 2 HTTP is removed. Preview 3 send keeps request-body intake running while awaiting
replay resolution: a streamed writer must reach its next durable call without deadlock.
Every method uses `Cancellable` guest drop, records `Cancelled`, and does not resend on replay.
Only crash-like loss leaves an incomplete send eligible for repair. A trap is never cancellation;
guest panic and deterministic traps are permanent failures, without changing infrastructure retries.

A P3 HTTP send uses `WriteRemote`. It repairs an incomplete `Start` in place and keeps the
operations recorded next to it. Nonresumable RDBMS handles complete incomplete calls with typed
loss under the original `Start`, without replacing the transaction or requerying the stream.
Transaction phase hints carry their owning scope's `Start` and are indexed before replay;
they must not be consumed positionally by another transaction.

## Saga attempts use semantic retry policies

After complete compensation, infallible SDK sagas resolve verb `saga` against the agent URN
with `attempt` and `error-kind` properties. The host's `next-retry-delay` uses the existing
retry evaluator and an opaque continuation; SDKs use durable clocks and timers. When no rule
matches, use the agent default. Reject unbounded saga policies; exhaustion and policy errors
return typed failures preserving the original failure. Each attempt and compensation appends
history; the policy bound keeps that history finite. Partial compensation stops retries.

TS, Effect, Scala and Go compensate catchable failures in reverse order. Propagate the original
exception or panic only after complete rollback; partial rollback retains both failures.
Effect external cancellation stops retries while retaining failure evidence in the Cause.
Rust WASM panics abort without compensation; Result failures, including exhaustion and partial
rollback from `infallible_transaction`, remain typed. MoonBit has no public saga helper.

## RPC

The key is derived from the durable call's `Start` index and reused by every attempt.
Streaming and non-streaming RPC follow the same
rule. Streaming session descriptors must exclude retry tracing and canonicalize environment-map
ordering without discarding execution-relevant configuration.
Only the first live dispatch to an ephemeral target may use
`InvocationFreshnessDisposition::KnownFresh`, after the caller durably commits its `Start`.
Every repair, retry, and replay dispatch uses `InvocationFreshnessDisposition::MayExist`.
Same-key retry attaches to the existing target invocation; it is never new work.
RPC preparation does not acquire target execution capacity. An execution-needing target
invocation durably enqueues its acceptance prefix before reporting acceptance, and caller
cancellation must not split that prefix. Settled read-only cache hits and coalesced followers do
not persist a separate invocation, result, or alias; only the miss owner follows normal durable
admission. A trigger returns a handle that observes its invocation by ID, so it admits with
`requires_own_record`, which skips the cache hit and keeps the read-only classification. Ephemeral targets are fail-stop; do not build resumption for them.

Every outgoing call carries the call tree from `outgoing_ancestors()`: an awaited call, a trigger
and a create extend the calling invocation's `InvocationAncestors` with (own agent, own
invocation), or with `AgentWork` from a snapshot save or load, after dropping from the own agent's
entry the invocations that the published status shows ended (`AgentStatusRecord::has_ended`) and
whose work can no longer run in the Store (`Invocations::may_run`: a settled invocation keeps
occupying the agent while its late work can start a host call); a tool body's call uses its owner invocation's tree; a schedule sends an empty tree. The tree is
recorded in the call's `Start` request. A resend after replay builds the tree again from a status
that can show other ends; the target's idempotency check does not compare trees, and an ended
invocation never occupies the target again. There is no self-call trap: a self-call
reaches the target's admission like any call, which refuses it with `reentrant-call` where it
would wait (`worker/AGENTS.md`). The entity arm's `OwnerLane::ensure_synchronous_owner_call`
stays. An import that keeps the calling invocation waiting for another agent must hold the calling
invocation for its wait (`ResidentWork::hold`), as the creating path of `upsert` does
(`upsert_access`), so a call back from that agent is refused and not left to hang.
`reentrant-call` is permanent. Every call that requests an invocation (an awaited call, a trigger,
a schedule and a create, and the trigger and the schedule of a tool) also names its parent: `outgoing_parent_invocation()`, the invocation
that `current_invocation_id()` gives, or `AgentWork` of the own agent. That is the invocation that
the host call is attributed to, also a settled invocation whose task still runs, because the
attributed lookup reads its retained record; for a tool body it is the owner invocation. A
schedule names it too, although its tree is empty. The target records it as `parent_invocation`
in the invocation's payload. No reentrancy or authority decision reads it, but it is part of the
payload that an awaited call's reservation holds, so the dispatch and the repair of a reserved
call give the parent of the committed binding. It is computed when the call is made, like the
caller, so replay and repair send the same parent. Only a trusted internal caller can set it.
A target's `PendingBoundFull` is transient with a floor:
`rpc_retry_floor` raises the next delay to its `Retry-After` (`raise_next_delay_to`) before the
inline, durable-wait or trap choice, on every retry path of invoke-and-await (streaming ones with
`TaskRetry::AdmissionOnly`, which also covers `AwaitedRpcReservationLost`) and trigger. Guests see
it as `remote-internal-error` only when the policy is exhausted.

An `invoke-and-await` call that lends a scope card records the lend's outcome in its own `Start`.
Before any `Start`, the call refuses only a handle that is invalid or names no scope card; that
depends on the resource table alone. A live call decides the lend with its target permission,
at a synchronized card-event boundary (`permissions::decide_scope_card_lend`): it refuses a
handle that the attributed invocation does not hold (a retired handle is held by none), a card
that the export return hid, and a card with a revoked or expired root. A refusal is the
`Start`'s denial, so the call has one `Start`, one `End` and one marker and dispatches nothing;
an allowed lend records the scope card in the request. Replay and repair take the outcome and
the lent card from the claimed `Start` and never read the handle's held or retired state.

Owned asynchronous RPC operations register with the owner's suspension coordinator when the
operation starts, including before the guest consumes the result. Their passive remote waits can
qualify after `rpc_suspend_after`, but every owner participant must also be eligible and
runtime-blocked. Active work and borrowed synchronous RPC/preparation veto automatic suspension. The
coordinator rechecks after `wait_suspend_check_interval`. Before it suspends the owner, each
eligible RPC wait on an invocation (an awaited call's task, a handle `await`) registers the waiting
agent with the invocation's owner (`RegisterWaiter`), again at every attempt. That owner records the
waiter in its oplog (`RpcWaiterRegistered`, folded into the status), wakes it when the invocation
has a result (`publish_completion`, and every start of the owner for results whose wake is not
recorded), retries a wake that fails a few times, and records the wake (`RpcWaitersWoken`). The
registry has no other storage. So a registered wait schedules its wakeup only
`rpc_wake_fallback_after` later, a fallback for a lost wake; a wait that did not register, or whose
registration did not answer within the registration timeout (5 s), polls every `rpc_poll_after`, so
a slow target delays the suspension by at most that timeout. A registration that finds the result
already committed holds off the suspension. The guest import's wait of an awaited call follows its
task and adds no deadline of its own. The coordinator durably schedules the earliest wakeup among
the waits, then revalidates eligibility before suspending. A resume that arrives after the
invocation loop decided to suspend is repeated once the worker stopped. Ordinary reconstruction uses
the same logical RPC key; a wake is only a hint and never replaces replay. This is proactive
scheduling only: never gate explicit interruption or arbitrary Store loss on eligibility, and do not
add a feature-specific recovery path or immediate restart beyond `stop_suspended`'s repeat of a
resume that arrived during the stop.

## Filesystem effects

The invocations and tool bodies of an agent share its filesystem, and replay applies every effect
again, so the order of effects is recorded. Run every effect of a file operation that reads or
changes state another invocation can see, and every delivery of a file stream result, through
`DurableWorkerCtx::filesystem_order` at the next ordering point of the operation's permission-check
`Start` (`FilesystemOrderingPoint`), or record its whole result as stat does. Do not run such an
effect outside it, and do not record file data. Check the permission first and the descriptor
kind inside the effect, so a denied guest gets `NotPermitted`. A file stream keeps no generation
handle or lease between operations.

## File locks

`golem:file-lock` gives the Stores of an agent the file locks that WASI lacks; the Golem SQLite VFS
takes them where SQLite would take an operating-system lock. The owner's table
(`worker/file_locks.rs`) holds them, and each Store holds its own in a `FileLockHolder` that
releases them when the Store ends, also when it traps. `acquire` is one `ReadLocal` call: the live
call waits in the table up to `file_lock_wait_timeout`, and a replayed call returns the recorded
result without waiting. After the call, a grant makes the Store a holder in both cases, so a
recovered Store keeps the locks its history holds and a live waiter waits for them. `release`
records nothing: it has no result, and the guest releases at the same points in every run. A
Store that holds a file lock is not at a snapshot boundary (`SnapshotBoundaryBlocker::HeldFileLock`).

## RDBMS concurrency

The `golem:rdbms` async accessor imports use the shared durable async helpers (`rdbms/access.rs`, `rdbms/ops.rs`). Pool calls on one connection handle may overlap; overlapping operations have no issue-order guarantee. Resource identity checks still apply. Use the adapters' existing transaction connection and cursor locks, not a host FIFO, active-operation counter or child-`End` drain.

Select the transaction closer before the first await. That sticky selection gives one commit, rollback or drop operation ownership of the protocol; refuse duplicate terminals with a typed error after a closer is selected. SQLx stops admitting application statements under its existing connection lock during precommit or pre-rollback preparation. Native finalization remains permitted, but application statements after closure do not. A transaction terminal may precede the `End` of a child statement whose database work already finished; replay resolves each call by its `Start`, not by cross-operation terminal order.

Retain the selected closer's replay resolution, native finalization and accepted terminal recording in the context-owned resource entry. Trapped-Store cleanup resumes those continuations rather than repeating a native commit or an accepted `End`. Release retained result-stream entries before awaiting transaction cleanup, because a partial SQLx cursor can hold the connection mutex that finalization needs.

Native SQLx transaction cursors retain the physical connection until exhaustion or drop; preserve their cursor mutex and `OnceCell`. On Ignite, another statement can run between stream reads. Dispatched database work remains Store-owned through its `End` even if the guest discards the future. Before dispatch, use the shared helpers' cancellation policy. Do not promise that cancellation withdraws driver-blocked SQL after dispatch, or that another operation persists its cancellation before an effect. Resource-loss handling and transaction protocol/status recovery remain unchanged.

## Durable streams

- The producer's oplog (`StreamRegistered`/`StreamItems`/`StreamTerminal`) and the
  consumer's `StreamSession` journal are the only authoritative stream state. Commit before
  `DurableLiveStreamBus::publish_committed`; the bus, readers, sockets and transports are
  resumable optimizations and must never be the only holder of an item or terminal.
- Consumers resume by `StreamOffset` / `consumer_read_ordinal`, never by connection state.
- Stream liveness is bound to the durable `AgentFingerprint` of the producer; every place a stream
  identity crosses a boundary checks it (`validate_forwarded_mapping`, producer-side
  `CorruptHistory` checks). Reject mismatches rather than reattaching to a recreated agent.
- Every stream is finalized exactly once. The first selected terminal fences competing terminals;
  completed replay still validates the exact recorded terminal. Do not add a second finalization path.
- Reconstruct terminal outputs from committed records without requiring the finished consumer to
  reattach. Open agent-RPC outputs still require an active attachment before production.
- Stream entries are hints and must stay hints: they take part in no `Start`/terminal pairing and
  never satisfy a claim. Guest-consumed `ConsumerItemValue` and `ConsumerTerminal` records reserve
  their replay position until Wasmtime's per-read observer confirms guest consumption. Host
  projection records remain ordinary skippable hints.
- The RPC result is completed (stripped of streams) before the stream-bearing value reaches the
  guest; do not assume an open stream implies an incomplete RPC `Start`.
- Native guest reads append one consumer journal record at Wasmtime's per-read consumption
  observer, not at host take time. Its oplog position is the guest boundary; there is no extra
  durable call or delivery marker. After cursor/source readiness, guest observations wait for
  a fresh blocked wait and share the Store's one-event-per-block gate with accessor completions,
  live and replay alike. Replay first claims every earlier retained Start of the consuming
  invocation, including host-internal descendants; import issuance alone does not release a read.
  The exception is an import that is still open at the read and that starts with
  `HostInternalCalls::ClaimedAfterResolution`: it claims its host-internal calls only after it
  resolves, so the read does not wait for them.
  Host-side takes do not use this gate. Packed bytes record only the consumed portion. A crash before
  consumption leaves no record and recovery re-reads the source by offset. Host projections keep
  take-time journaling. A zero-progress native read cancellation retains the producer's receive
  and prepared observation for the next read; only dropping the readable end cancels the durable
  source. A retained receive keeps its original runtime activity binding; a later transfer stays
  unclassified until it completes. Finishing the original activity is not owner suspension and
  must not prevent the receive from returning. Native read cancellation does not yet reconstruct
  the inline-versus-blocked return disposition. If cancellation cannot retain a recorded guest
  delivery, replay fails with `UnexpectedOplogEntry` and poisons the shared cursor instead of
  discarding the value or waiting forever. The canonical cancellation policy is unchanged; do not
  force always-blocked returns.
- Retained history preserves logical consumer input, including its ordinal, source offset and nested
  reader identities. Re-executing a read whose physical boundary a cut deleted appends one
  consumer record with `reobserves` referencing the original record. Append and replay validate
  identical logical content. A re-observation reserves its new guest boundary but advances no
  consumer progress and introduces no nested readers; their identities retain the original index.
- The stdin of a tool call that a client started is read by the component body itself
  (`DurableToolStdinProducer`): each chunk and the terminal its guest takes is a guest observation
  whose parent is the entity `Start`, or the custom or batched scope that is open at the read. Do
  not put a host task or a buffer between that durable input and the guest: what a host takes ahead
  of the body has no place among the body's recorded calls, and a replay then hands it over too
  early or, after a restart, in another order. In completed replay a read past the recorded journal
  stays pending. In incomplete replay it takes live input only after the natural replay tail and
  after the body claimed every call it recorded: the cursor moves past an unclaimed `Start`, so the
  tail alone can come before a call that the body still makes. A reader that is dropped cancels
  nothing; the end of the session cancels the unread input. The records keep the session's
  attribution, so `has_visible_scope_descendant` consults the cursor's `stream_observations` to see
  that such a body has started; do not send it through the empty-scope shortcut. Only a native
  body (`EntityActivationSource::Host`) gets an attachment that a host task fills.

## Entity bodies and tool invocations

An *entity* is a transient guest body that runs inside an agent's durable context but is not the
agent: a tool sidecar or a tool middleware (`AgentEntity::{Tool, ToolMiddleware}`,
`golem-common/src/model/entity.rs`). It gets its own Wasmtime `Store` and attaches to the
owner's `AgentFilesystem` generation (`OwnerRuntimeResources`, `worker/instance/mod.rs`), so its
filesystem effects are the agent's; that is why completed bodies are re-executed on replay
rather than replaced by a recorded result.

- Entity bodies (`entity.rs`, `tool/`) record into the **owner's** oplog with
  `parent_start_index`; they have no oplog or cursor of their own. Entity Stores clone the owner's
  `ReplayState` and share its cursor.
- The guest receives an accepted tool result only through a `golem::tool::internal::await-invoke-results`
  call (`tool/execution.rs::observe_tool_invoke_plans`). Its `CompletionDelivered` marker is the
  guest boundary. Do not return an entity result to the guest outside this call: host tasks
  select the entity terminal, so its position in the oplog is not the guest's receipt.
- The entity `Start` index is the entity invocation id and its terminal is a plain `End` or
  `Cancelled`. Dropping before terminal selection leaves the `Start` incomplete
  (`LeaveIncompleteOnDrop`). An allowlisted permanent guest instruction trap records an `End`
  with `body_execution: Trapped` and `RemoteInternalError`; other trap paths leave recovery to
  the owner. There is no outer `call-tool` durable
  call around the entity invocation.
- Completed replay (`InvocationExecutionMode::ReplayingCompleted`) re-executes the body's guest
  export with its durable host calls replayed from the owner oplog, validates the claim, then
  releases the recorded terminal. Completed external effects are never performed again; the guest
  export itself does run again — unless the recorded terminal carries
  `body_execution: Skipped` (admission rejected before the body ran, or an earlier result reused), in which case
  `execute_recorded_skipped_tool_call` returns it without a body. Incomplete replay completes
  under the original `Start` index.
- Trapped replay also rebuilds shared filesystem effects and partial stdout, then validates the
  exact terminal and descendants. `permanent_tool_guest_trap` in `worker/invocation.rs` accepts
  only fixed Wasm instruction traps and uncaught Wasm exceptions, not typed quotas, exhausted host
  policy, OOM, infrastructure or lifecycle failures, regardless of retry exhaustion. Physical Store
  destruction retains the original `Ctx` for cleanup. Supervisors independent of the caller Store cancel a failed parent's
  descendants, preserve selected outcomes and unrelated siblings, and settle before result release.
  Stream completion is independent: a completed stream does not become failed with the result.
- An entity Store's liveness is its own (`store_is_live`): `ReplayingCompleted` is never live;
  `ReplayingIncomplete`/`Live` become live when `PendingReplayToLive::finish_at` sets
  `local_live_tail`, which for incomplete tool entities first requires
  `activate_live_attachment_memory_accounting` to admit them. Completed replays use historical
  memory charges, not current pressure.

## Snapshotting

Snapshot save/load runs in snapshotting mode (`durability_is_suppressed` ==
`snapshotting_mode`): durable calls neither append nor consume entries (`DurableCallSession` with
`persisted: false`). For now, both hooks run read-only (`read_only_method` of `save-snapshot`
and `load-snapshot`), so write calls and the tool-attachment constructors are refused before they
open or create anything. This is an interim restriction, not the permanent contract of the hooks;
until it changes, do not add write paths for snapshotting mode. Snapshot admission is governed by `SnapshotBoundaryConditions`; do not add
parallel boundary predicates.
Automatic snapshots are revision-scoped baselines chosen at instance creation
(`worker/snapshot_selection.rs`): the last usable entry, else the previous usable entry that the
status fold keeps. A deterministic load failure or divergent replay suffix rejects exactly that
entry and recreates the full instance context; the start then tries the previous usable entry,
and else the authoritative manual-update baseline (never pre-migration history). The
fingerprint-scoped set of rejected entries is persisted only after that fallback succeeds and
before readiness is published; payload-download and filesystem-restore failures skip only that
entry for the startup attempt.
Failure to load a manual-update snapshot is terminal and retains the underlying cause.

## Spawned store tasks

Tasks spawned on the store (`tail_work.rs`) may park across invocation settlement at guest-driven
waits, passive markerless-completion replay-tail waits after durable finalization, or a destructor's
passive wait for sibling history. A recorded-marker wait also parks its passive progress wait
while an invocation boundary (a terminal, an `AgentInvocationSettled` or another invocation's
`AgentInvocationStarted`) lies between the cursor and the marker: a reader retained across
invocations is consumed in a later invocation, which cannot replay until this one settles. Cursor
operations and waits for a marker in the current invocation remain active.
A destructor whose terminal is missing can repair only after the natural replay-to-live transition,
and only once the loop runs an invocation that the recorded history has not closed
(`ReplayState::await_unclosed_invocation`).
The task becomes active before performing effects or appending a terminal. A task keeps the
attribution of the invocation that spawned it, also when it resumes in a later invocation, and
counts on that invocation while it is open; work that starts or resumes after its invocation
settled is agent-level work (`TailWorkTracker::counts`). An invocation whose result was recorded
at the export's return settles at its own end, when its export task group exited and its own
work is settled, or when the agent is idle; agent-level work and the work of other invocations
never hold its `AgentInvocationSettled`. They hold only idle: on a serial agent the serial gate
runs the Store until the agent is idle after `AgentInvocationSettled` and before the next
`AgentInvocationStarted`, live and in replay, so every entry they record lies before the next
start and replays there. On an agent that is not serial there is no serial gate, but the last
invocation of a busy period waits for idle after its settlement (`InFlightPhase::AwaitingIdle`),
so such work runs without another invocation, live and in replay. Replay runs the
busy period's event loop, which runs such work where its entries lie, and reads the next
`AgentInvocationStarted` only when it is at the cursor's head
(`ReplayState::wait_for_agent_invocation_started_at_head`, which consumes nothing but hints that
no work owns) and, while other invocations are in flight, the guest then blocks
(`RuntimeStore::next_guest_block`), where the live start was recorded. Agent-level work reads
the agent-level entry, never the entry of the invocation the loop focuses
(`Invocations::key`). A stream read observer, which Wasmtime runs later and
outside the reading task, runs under the attribution captured when the read registered it, and a
host stream that the event loop polls keeps the invocation of the guest thread that last polled it
(`Attributed`), so a read records for the invocation that made it, whichever invocation the loop
runs. Other host work that the event loop polls outside any task runs as the invocation the loop
runs (`run_event_loop_until`). The settled path settles that work before `AgentInvocationFinished`.
Work that must survive a restart belongs in the oplog, not in a task.

## Invocation anchors and the authority cut-off

The result of a successful constructor and of an agent method that uses no streams is recorded
when the guest calls `task.return`; the invocation's background work drains after it. Replay mirrors this: the
invocation's replay anchor opens at its `AgentInvocationStarted`, replay consumes its terminal at
the return, and the anchor closes at its `AgentInvocationSettled` or at the replay tail, where
the Store settles it live. The invocation's `Start`/`End` entries may follow its terminal, so
abandoned-`Start` checks and the closed-anchor rule run when the anchor closes, never at the
terminal. The walk to the recorded `AgentInvocationSettled` runs inside the Store's event loop
(`SettlementWalk`), so other work of the agent whose entries lie before it keeps running. The walk
waits at an entry of other work, such as the resumed work of a closed invocation, until that work
consumes it. When the agent is idle and the entry is still at the head, the walk reports a
divergence.

The return also ends the invocation's lent authority. The export call's return signal marks the
invocation's `ExportReturned` inside `task.return`, and the Store's `CallingHost` hook applies the
final outcome before the next host call. From then on the authority view (`authority()`) hides
the lent scope card: a call made after the return sees no lent card, and refuses a handle to that
card, or to a card derived from it, for lending or as a derivation parent. Cards the agent
derived from its own wallet stay usable. A call made before the return keeps its admitted
authority after its awaits: read authority only through the view, and run every synchronous
Store access of an accessor's host code that can follow an await through `with_import_access`,
so store tasks it spawns capture the same cut-off state
(`CapturedAttribution`). Attribution is not cut off: `invocation-id()` and the invocation key of
background work stay the method's, and the scope card stays installed until the drain ends.
Code that must see the installed card regardless of the caller, such as replay application of
root cards, uses the admitted card explicitly.

Data that an owner attaches to an invocation follows the hooks of `InvocationData`
(`invocation_lifecycle.rs`): start, recovery, final outcome, next invocation and fork. Change it
only there. A suspension, a crash, a retried trap or an interrupt that the agent can resume from is
not a final outcome: end such a guest call with `GuestCallEnd::Undecided`. An ephemeral agent never
resumes after an interrupt, so there the interrupt is the final outcome. A hook records nothing, so
derive its data from the recorded acceptance on recovery and call no external service.

Work that resumes after its invocation settled still belongs to that invocation. It reads the record
that `Invocations::close` keeps: the invocation's ID, caller, ancestry, strictness, call counts,
ordinals and retry point. Its authority is the agent's own, with no scope card, and its streams are
agent-level streams. It never reads the entry of the invocation the loop runs. Read this state
through `invocation_state()`, `authority()`, `streams()` and `get_current_idempotency_key()`. Do not
add a side table of what late work keeps: put per-invocation state in `InvocationExecutionState`.
Host work that outlives its invocation must hold a `CapturedAttribution` or be `Attributed`, because
that keeps the record alive. Scope-card transitions of the loop write the loop's entry, and a change
to what every authority derives from the wallet goes over `Invocations::authorities_mut()`.
