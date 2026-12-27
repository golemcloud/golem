# Worked oplog timelines

Each timeline lists the oplog as the previous incarnation left it, then what the reconstructing
incarnation does with it. Indices are illustrative and the `Start`/`End` shapes are simplified
(real entries carry function names, payload references and timestamps). `(h)` marks hint entries
that replay skips positionally. Owners are the functions that implement the behaviour.

## 1. Durable host call, happy path

Guest calls a nondeterministic host function (say a key-value `get`), receives the result, and
continues.

```
#10 AgentInvocationStarted
#11 Start { fn: keyvalue/get, request: k }        begin_durable_function → DurableCallSession
#12 End   { start_index: 11, response: Some(v) }  live action finished
#13 CompletionDelivered { start_index: 11 } (h)   guest observed v (tail op of the host fn)
#14 ... guest continues ...
```

Replay: claim `Start#11` by identity (`StartClaim`), resolve `End#12` through
`ReplayStarts` under the cursor lock, classify as `Delivered`, release `v` to the guest at the boundary
recorded by `#13` (`CompletionDelivery::AtMarker`). No live action runs.
Owners: `concurrent/call/`, `concurrent/delivery.rs`, `replay_state/cursor/retained.rs`.

## 2. Crash after `End`, before guest observation

```
#11 Start { fn: http/send, request: req }
#12 End   { start_index: 11, response: resp }
     ✕ crash: guest never observed resp, no marker written
```

Replay: `Start#11` matches, `End#12` resolves, and `classify_replay_resolution` yields
`Delivered` with `CompletionDelivery::AtReplayTail` because no `CompletionDelivered`/`Discarded`
follows. The response is withheld until the cursor drains to its natural tail
(`await_natural_tail_end`, which waits for exhaustion, not for Live publication); the delivery
token is then live-armed and the guest receives `resp` as its first post-replay observation,
writing `CompletionDelivered` for the next incarnation. The HTTP request is **not** re-sent.
Owners: `concurrent/call.rs::classify_replay_resolution`,
`replay_state/resolution.rs::await_natural_tail_end`, `concurrent/delivery.rs`.

Wrong models: "re-execute because it was not delivered" (duplicates the effect) and "deliver
immediately during replay" (moves the guest-observation boundary into replay, so a later live call
may be issued while history is still being consumed).

## 3. Crash after `Start`, before `End`

```
#11 Start { fn: keyvalue/get, request: k }
     ✕ crash
```

Replay: `Start#11` matches but has no terminal — `CallReplayOutcome::Incomplete`. For re-executable
`DurableFunctionType`s the live action runs again under the *same* `Start` (no new `Start` is
appended; `End` is appended when it finishes). This includes `WriteRemote`; external peers must
deduplicate ambiguous writes. Batched and transactional owners decide recovery; nonresumable
resources return typed loss instead of deleting a suffix. Owner: `concurrent/call.rs::run`,
`durability.rs`.

Trap variant: if the guest trapped while the call was in flight, `abandon_for_trap` leaves the
`Start` incomplete in exactly the same shape. A trap is never recorded as `Cancelled`.

### 3a. Recovery data is temporarily unavailable

Reading a recorded result can fail because Golem's payload backend is temporarily unavailable.
This is an infrastructure reconstruction failure, not a new HTTP response.

```
#19 Start { fn: durable read }
#20 End   { start_index: 19, response: first 256 bytes }
#21 Start { fn: durable read }
     payload backend unavailable while counting delivered bytes
#22 Error { kind: Recovery, retry_policy_state: None } (h)
     ✕ Store and filesystem window are destroyed; #21 gets no terminal
```

This is not an HTTP response and not an application failure. The host abandons the non-cancellable
durable session deliberately, preserving `Start#21` without inventing `End` or `Cancelled`.
`RecoveryRequired` reaches the invocation loop before generic trap classification. The loop keeps
the accepted invocation pending, records Recovery without changing semantic retry state, waits for
infrastructure backoff, and creates a new physical runtime. Replay consumes the completed prefix
and repairs the unfinished response-body operation. A second backend failure may leave another
unfinished physical child and another Recovery hint; it still does not consume application retry
budget. Once storage recovers, the original invocation key completes once with the exact assembled
bytes.

A missing or malformed payload is different: it is corrupt history, so it follows bounded ordinary
failure handling rather than Recovery forever. A valid payload followed by an invalid HTTP resume
response is a genuine HTTP/content failure and remains guest-visible. External HTTP effects retain
their normal idempotency contract; reconstruction does not make a peer exactly-once unless it
honours the request's idempotency key.

## 4. Guest drops a pending completion

```
#11 Start { fn: http/send, request: req }
#12 End   { start_index: 11, response: resp }
#13 CompletionDiscarded { start_index: 11 } (h)   guest dropped the future without reading it
```

Replay: classification `Undelivered`; accessor delivery stays pending, so no value reaches the
guest. Resource disposal need not occur at the same point: GC or snapshot restoration can move
the drop. Runtime-owned deferred resolution preserves the recorded terminal without blocking
the guest on intervening history. If the drop happened before host completion the entry is
`Cancelled { start_index: 11, partial }` instead — guest-initiated and markerless:
`partial: Some` classifies as `Delivered`/`Immediate` and replays the recorded partial response
without a delivery-marker gate; `partial: None` is `Undelivered`. Partial completion is not a
license to change actual guest observations. A missing terminal waits for the natural
replay-to-live transition before live disposal under the original `Start`.

## 5. One invocation, end to end

```
#20 PendingAgentInvocation { invocation_id: I, payload } (h)   enqueue_worker_invocation_with_effect,
                                                     committed before the caller sees "accepted"
#21 AgentInvocationStarted { invocation_id: I, ... } invocation loop picked it up
#22..#40 durable calls of the invocation
#41 AgentInvocationFinished { invocation_id: I, result: R, awaits_settlement }
                                                     on_agent_invocation_success at the export's
                                                     return, CommitLevel::Always, then waiters are
                                                     notified
#42 AgentInvocationSettled { invocation_id: I, consumed_fuel } (h)
                                                     on_agent_invocation_settled after the
                                                     background work drained (none here)
```

`I` is finalized from the caller's key `K`, its scope, the method and the agent fingerprint (see
"Invocation identity" in `SKILL.md`). Crash before `#20` commits: the caller was never told
"accepted"; it retries with the same key, which finalizes to the same `I`.
Crash after `#20`, before `#21`: reconstruction folds status from the oplog, sees the pending
invocation, and runs it. Crash between `#21` and `#41`: `replay` replays the recorded prefix
of this invocation, then the guest continues live from the tail; a recorded `#41` that names
another invocation is a divergence. Crash between `#41` and `#42`: the status fold keeps the
agent `Running` (`I` is `Settling` in `AgentStatusRecord::running`), so recovery restarts it without an outside call;
replay consumes `#41` at the return without a new result, and the drain continues live and
appends `#42`. Crash after `#41`, in either window: a repeated call with key `K`, the same
method and the same caller finalizes to `I`, hits `lookup_invocation_result` and returns `R`
without touching the guest. A different input under the same `I` is an `IdempotencyConflict`.
Test: `tests/api/mod.rs::invoking_with_same_idempotency_key_is_idempotent_after_restart`.

During replay `on_agent_invocation_success` compares the recomputed result with `#41` via
`replay_equivalent`; a mismatch is an `unexpected_oplog_entry` error, i.e. a determinism failure.
Failures take `on_invocation_failure`; whether a failed invocation is terminalized in the oplog
depends on the retry decision, so do not model a trap as `AgentInvocationFinished { Err }`.

## 6. Durable RPC exactly-once with a caller crash

Caller C invokes target T's `increment` through durable RPC.

```
Caller C                                             Target T
#30 Start { fn: rpc/invoke-and-await, request }      
    key = derive_idempotency_key(#30)                
    dispatch(Internal(key)) ───────────────────────▶ #5 PendingAgentInvocation { invocation_id: I } (h)
                                                     #6 AgentInvocationStarted { invocation_id: I }
                                                     ... counter 0 → 1 ...
                                                     #9 AgentInvocationFinished { invocation_id: I, result: 1 }
                                                     #10 AgentInvocationSettled { invocation_id: I, consumed_fuel } (h)
     ✕ caller crashes before End
```

Caller reconstruction: `Start#30` is incomplete. RPC is a `WriteRemote` durable call, so the path
re-dispatches under the existing `Start` with the *same* key
(`InvocationFreshnessDisposition::MayExist`). The key finalizes to the same `I` against T's
unchanged fingerprint, so `lookup_invocation_result(I)` is not `New`; it attaches to invocation `#6..#10` and returns
`1`. C appends `End { start_index: 30, response: 1 }`. Two caller attempts, one target
execution, counter 1.

What a test must assert: T's counter (a provider-side effect) equals 1, the key observed by T is
identical across both attempts, and C's oplog shows one `Start` with one `End`. Asserting only
that C got `1` proves nothing, because a duplicated increment would also return a value.
Tests: `tests/api/mod.rs::lost_card_transfer_response_converges_after_source_and_target_restart`
(wrapped proxy drops the response, both sides restart, two proxy attempts, one target admission);
`tests/rpc.rs::counter_resource_test_2_with_restart` covers the weaker "completed call is not
re-executed across restart" property (1 then 2).

The asynchronous `trigger` and non-streaming `invoke_and_await` calls record an admitted call as
`Start(span_started = S) → End(span_finished = S)` (or a `Cancelled` carrying the close).
Replay claims the call by its invocation id before restoring `S`; tracing metadata does not
participate in matching and the cursor has no span-specific tail. Each committed prefix is
recoverable:

- After `Start` alone, restore its opening and repair the incomplete call under the original key
  through normal re-execution eligibility.
- After `End`, reuse the recorded result without dispatching and apply its embedded close. There
  is no separate positional span entry to consume or append.
- After `Cancelled`, replay the existing cancellation owner and apply its embedded close once.

Synchronous local denials remain spanless and persist the denial decision in the request before
`End(Denied)`, so incomplete replay completes the denial without dispatch or re-authorization.
An awaited call that fails validation returns its error without a `Start`; a denied awaited
call records its denial in the `Start` and closes its embedded span in the `End`.

Resource and guest-created spans can outlive their opening call. Explicit finish and successful
attribute mutation are short ordinary local operations whose terminals carry the close or
applied updates; they do not hold the opening call for the span lifetime. A span-only resource
drop instead closes resident state without a durable call or replay claim. Only a live Store
with a recorded opening appends a `SpanClosed` hint naming that opening `Start`; replay does
not claim the hint. HTTP response disposal avoids a second close when the send terminal
already closed the span. Drops that terminate real durable effects retain their terminals and
defer replay waits outside the guest thread.

## 7. Individual call repair keeps the RPC key

```
#50 Start { rpc/invoke-and-await, request }   key = derived(invocation key, #50)
     target accepts and completes; caller loses its Store before recording End
     → reconstruction re-dispatches the incomplete call with the same key
     target returns its recorded result, without executing again
#51 End   { start_index: 50 }
```

The original `Start` remains the call identity. Completed neighboring calls remain recorded.
A new saga attempt is different: after compensation, the SDK loops in guest code and appends new
calls. It does not erase the previous attempt or its compensation records.

## 8. Concurrent completions, one recorded delivery order

Two accessor calls A and B run concurrently; the host finishes B first in this run.

```
#60 Start A
#61 Start B
#62 End B
#63 End A
#64 CompletionDelivered A (h)    guest happened to observe A first
#65 CompletionDelivered B (h)
```

Replay: both `Start`s are claimed by identity (scheduling order of `Start`s is not reproduced,
only the per-task initiation order is), both `End`s are prefetched, but A is released to the
guest first and B second because the markers say so. Host completion order (#62 before #63) is
not a guest input; delivery order (#64 before #65) is. Owner: `ReplayDeliveryBarrier`,
`CompletionDelivery::AtMarker`. `tests/concurrent_delivery_order.rs` establishes the runtime
property this relies on (bare Wasmtime, no oplog); the marker mechanics are covered by
`replay_state/tests.rs` and `concurrent/tests.rs`.

## 9. Automatic update with snapshot

```
#40 Snapshot { filesystem_snapshot: p-… } (h)          record S of revision r1
#41 SnapshotConfirmed { p-… } (h)
#70 PendingUpdate { target revision r2, Automatic } (h)   admission P
    worker unloaded and reconstructed by the outer loop
#71 PendingUpdate { SnapshotAssistedAutomatic { r2, source r1, S = #40, p-… },
                    update_attempt_index: Some(#70) } (h)   strategy, frozen
    … tail #41..#70 and later source work replayed …
#90 SuccessfulUpdate { r2 } (h)
```

When the agent is loaded at `#70` and the upload of its newest record is not confirmed, the agent
waits for that upload before it unloads, so the update can select that record
(`Worker::confirm_filesystem_snapshot_before_an_update`, at most `confirmation_wait`).

Instance creation (`worker/mod.rs::create_instance`): `snapshot_selection::decide_start` sees the
unselected admission `#70` at the queue head, selects `S` (the last usable record of r1 that
passes; it can be newer than `#70`) and gives `PersistStrategy`. The start appends `#71` and
decides again. Now the head is a selected snapshot-assisted update, so the baseline is
`AssistedPending { S }`, the replay revision is r1, and the new instance is created for r2.
`plan_start` gives one `StartPlan`: restore the filesystem snapshot `p-…`, then load the
application snapshot of `#40` and skip `1..=#40`. `materialize` restores the tree; `prepare_instance`
then runs `try_load_snapshot` (the load hook runs in snapshotting mode: no oplog append or
consume) and `replay` replays the tail against the r2 component with r1's metadata. At
`ReplayFinished`, `update_state_to_new_component_revision(r2)` applies the initial-file rule from
r1 to r2, and `SuccessfulUpdate` is appended. The fold promotes `S` to `authoritative_snapshot`
with its name and keeps `component_revision_for_replay = r1`, so a later start from `S` restores
`p-…`, replays the tail with r1's metadata and applies the rule at the replayed `#90`.

Without a usable record, `#71` is a plain `Automatic` strategy: the baseline is the
authoritative baseline (or `INITIAL`), and `replay` replays all the remaining old history
against r2. A failure of an attempt goes through `start_outcome::decide`, which builds the
`FailedUpdate` (with `UPDATE_SNAPSHOT_INCOMPATIBLE`, `UPDATE_SNAPSHOT_UNAVAILABLE` or
`UPDATE_REPLAY_FAILED` among others) and returns `RetryDecision::Immediate`, so the outer loop
rebuilds on r1. Periodic records of r1 are never used as periodic baselines for r2
(`tests/hot_update.rs::auto_update_invalidates_snapshot_from_previous_revision`).

`SnapshotBased` differs: the save hook ran and the payload was recorded *before* unload;
`prepare_instance` requires the store to be live already and `finalize_pending_snapshot_update`
loads the payload into `r2`.

A cursor rewind cannot do this: the component revision and metadata come from instance
creation in the outer loop, not from the cursor.

With no update pending, failure to load an automatic snapshot or divergence while replaying its
recorded suffix rejects that exact record and returns `RetryDecision::Immediate`. The outer loop
recreates the full Store and revision/plugin context and selects again: the previous usable
record, the authoritative baseline, or a full replay, so history before a migration is never
replayed. Once preparation has succeeded, `prepare_instance` merges the rejected indexes into the
set stored under the worker's `AgentFingerprint` before publishing readiness. A payload-download
failure, or a filesystem snapshot that does not restore, is different: an in-memory unavailable
set skips the record only for that startup attempt and is cleared after a successful
preparation. A manual-update snapshot load failure is terminal and retains its cause.

## 10. Suspend, interrupt/resume, evict, restart: one path

```
... live invocation running ...
#80 Suspend (h)         or   #80 Interrupted (h)   or   #80 Restart (h) / nothing at all (crash)
```

In every case the `Store` is discarded. Infrastructure-owned `RecoveryRequired` follows the same
physical path: it records a Recovery error, retains the accepted invocation, and schedules a new
incarnation without touching semantic retry state. The next incarnation runs `prepare_instance` →
`replay` from the snapshot baseline to the tail and publishes Live. The hints annotate
*why* the previous incarnation stopped and drive status/scheduling (`Interrupted` stays
interrupted until resumed; `Suspend` resumes on demand; `Restart` recovers automatically), but the
reconstruction mechanism is identical.
Owners: `Worker::set_interrupting` (`Interrupt` / `Restart` / `Suspend`),
`worker/invocation_loop.rs::run`, `RetryDecision`.

For an interrupted active durable invocation, the resume request has this prefix:

```
#79 AgentInvocationStarted { invocation_id: I }
#80 Start { fn: p3/wait, ... }             pending when interrupted
#81 Interrupted (h)                        status = Interrupted
#82 Resumed (h)                            timestamp only; committed under the instance lock
     ... waiting for permits ...           status already = Running
     reconstruct #79..#82, continue K      no PendingAgentInvocation is appended
```

`start_if_needed_internal` first obtains the memory requirement. If that succeeds, while the
worker is still `Unloaded` under its instance lock, it appends and commits `Resumed` before moving
the resident state to `WaitingForPermit`. Folding `#82` therefore changes the status to `Running`
before the pending p3 wait can complete, even when permit admission delays reconstruction. The
hint carries no invocation key because the unfinished invocation is already identified by the
folded `current_idempotency_key`; it admits continuation rather than creating work.

The guard is deliberately narrow: durable mode, folded status `Interrupted`, and an active key.
`Restart` still follows automatic reconstruction and clean `Idle` semantics without `Resumed`;
ephemeral workers remain fail-stop and do not gain a resume path.

### 10a. Unloaded stops write ordinary lifecycle hints

```
attempt A establishes owner generation G
#90 Suspend (h)                  ordinary admission callback commits
     monitor request B accepted for the same owner G
     B freezes, fences and publishes its own cause; physical disposal joins
#91 Suspend (h)                  unloaded stop writes its ordinary hint

new Loading attempt C waits before establishing an owner
     shared resident counter is still G
     C accepts a Suspend and joins its own stop/disposal
#92 Suspend (h)                  C also writes its ordinary hint
```

The unloaded path does not deduplicate lifecycle hints by status or resident provenance. Duplicate
Suspend hints do not create invocation results or replace committed results. The ordinary callback
and status actor retain invocation persistence, and invocation exit still uses FIFO status to avoid
recording a second invocation failure. A taken no-body stop retains its physical-disposal obligation
independently of public receipt availability. Resource-release observation scopes still roll over
after an established owner; that bookkeeping does not decide whether a marker is written.
Owners: `worker/invocation_loop.rs::handle_unloaded_interrupt`,
`worker/mod.rs::commit_pending_terminal_stop`.
Tests: `tests/api/interruption/lifecycle/admission.rs` and
`tests/api/interruption/lifecycle/windows/retained_terminal.rs`.

## 11. Streaming RPC: producer restart mid-stream

Caller C invokes `P.generate()` whose result is an output stream. Two oplogs are involved.

```
Caller C oplog                                   Producer P oplog
#20 Start { fn: rpc/invoke-and-await, P.generate } #40 PendingAgentInvocation { invocation_id: from(derived(C#20)) } (h)
#21 StreamSession { CallerAttempt { attempt_id } } (h)
#22 StreamSession { Prepared / Attached }         (h)  #41 AgentInvocationStarted
                                                  #42 StreamRegistered { stream, fingerprint(P) } (h)
                                                  #43 StreamItems { first_sequence: 0, items a,b } (h)
#23 StreamSession { ConsumerItemValue a, ordinal 0, source_offset (43,0) } (h)
#24 StreamSession { ConsumerItemValue b, ordinal 1, source_offset (43,1) } (h)
                                                  #44 StreamItems { first_sequence: 2, items c } (h)
                                                       ✕ P's executor dies; C's bus reader closes
```

P reconstructs: replays #40–#44 (all stream records are hints; the guest's writes are re-driven
from recorded inputs and the producer resumes writing at sequence 3), then continues live and
eventually appends `StreamEnd`. On C's side the RPC `End` for `#20` may or may not be recorded
yet: the synchronous streaming path completes the durable call with the result stripped of
streams before handing the stream to the guest. Either way C never re-executes P: an incomplete
`Start#20` re-dispatches with the same key and attaches to P's `#40`; a completed one returns the
recorded result. C's consumer resubscribes; the live
subscription samples the bus high-water, and `read_segment` fetches P's committed segments after
C's last `source_offset` `(43,1)`, so `c` at `(44,0)` is delivered exactly once and `a`, `b` are
never re-delivered.
Owners: `DurableStreamStore::write_items`, `DurableLiveStreamBus::{subscribe,
publish_committed}`, `durable_session/mod.rs::StreamSession`,
`wasm_rpc/mod.rs::spawn_streaming_invoke_and_await_task`. The store owns the local journal,
admission, commit and publication path; the per-invocation runtime owns binding-local mappings,
and pure control/topology projections live in `durable_stream/session_state.rs`. This changes no
wire or oplog format.
Test: `tests/rpc.rs::callee_recovery_continues_output_after_committed_item`.

## 12. Streaming RPC: consumer restart after partial read

```
Caller C oplog (as left behind)
#20 Start { rpc P.generate }                #23 StreamSession { ConsumerItemValue a, ordinal 0 } (h)
#21 StreamSession { CallerAttempt }   (h)   #24 StreamSession { ConsumerItemValue b, ordinal 1 } (h)
#22 StreamSession { Attached }        (h)        ✕ C's executor dies before observing c
```

C reconstructs: `Start#20` is claimed (completed or incomplete, see timeline 11) and the guest
reaches the stream read again; `caller_attempt_id` returns the persisted `attempt_id` instead of
minting a new one; the consumer journal replays `a`, `b` by `consumer_read_ordinal`, then the
session reattaches to P by fingerprint and reads from offset `(43,1)` onward. If P had been
deleted and recreated in the meantime, the fingerprint checks (`validate_forwarded_mapping`,
producer-side `CorruptHistory`) reject the mismatch rather than splicing a different producer's
items into the session. Three windows matter: setup done but result not recorded; result recorded
with partial consumption; invocation finished with session cleanup (protocol terminals,
`Finished`) still pending — the last is completed by
`invocation_loop.rs::agent_invocation_finished` after `AgentInvocationFinished`.
Test: `tests/rpc.rs::caller_recovery_restarts_input_drain_after_rpc_result_commit`,
`durable_streaming_input_recovers_after_executor_restart`.

## 13. Streaming RPC: invocation ends with streams open

```
Producer P oplog
#42 StreamRegistered { out }                            (h)
#43 StreamItems { ... }                                 (h)
#45 AgentInvocationFinished { result }     the guest returned without ending `out`
                                           (a failed invocation goes through on_invocation_failure
                                            instead and is terminalized per the retry decision)
#46 StreamEnd { out, result: ErrorContext, authored_by: Protocol }   (h)
#47 StreamSession { Finished }                          (h)
```

On completion (or terminal failure) of the producing invocation,
`invocation_loop.rs::agent_invocation_finished` runs `complete_durable_streaming_session`: open
inputs get `StreamCancel { reason: InvocationFailed | Protocol, authored_by: Protocol }`, open
outputs get a protocol `StreamEnd`, then `Finished` is appended. These hints legitimately follow
`AgentInvocationFinished`. A later guest terminal for the same stream is fenced by the protocol
one; consumers observe one terminal.
Test: `tests/rpc.rs::malformed_request_after_streaming_result_terminalizes_open_streams`.

## 14. Tool invocation through an entity body

The owner agent O calls a tool; the body runs in a transient entity `Store` but records into O's
oplog.

```
Owner O oplog
#60 ... discovery snapshot / authorization (durable ordinary Start/End pairs) ...
#61 Start { fn: golem-entity-invoke, entity: sidecar }              entity invocation id = 61
                                                                    (dispatch_tool_call; no outer
                                                                     call-tool Start wraps it)
#62 Start { fn: http/send, parent_start_index: 61 }                 body's own host call
#63 End   { start_index: 62, response }
#64 CompletionDelivered { start_index: 62 } (h)
#65 Start { fn: tool::internal::await-invoke-results, invocations: [61] } O awaits the result
#66 End   { start_index: 61, response: tool result }                body finished → terminal
#67 End   { start_index: 65 }
#68 CompletionDelivered { start_index: 65 } (h)                     O received the result
```

#66 records how the body ended; host tasks select it, so its position says nothing about when
O saw the result. O's result await (native async `invoke-and-await` or middleware
`underlying-invoke-result.get`) is its own guest-facing call #65, and #68
is the guest boundary. Replay releases the result at #68, at a blocked wait.

Completed replay (`InvocationExecutionMode::ReplayingCompleted`): `StartClaim::owned_tool_invocation`
claims #61; a fresh body `Store` is created, sharing O's cursor; `invoke_tool_sidecar` calls the
sidecar's guest export again (the body **is** re-executed) and its `http/send` at #62 is resolved
as `Delivered` from #63/#64 — no live HTTP; once the body has reconstructed, `drive_access`
validates and releases the recorded #66. The observable contract is "no repeated external
effect", not "the sidecar export is skipped". Memory for attachments is charged from the
historical record, not current pressure.

Incomplete replay (crash between #61 and #66): `ReplayingIncomplete` switches the body to live,
`activate_live_attachment_memory_accounting` must return `Admitted` (or a rejection is persisted),
`PendingReplayToLive::finish` with `ReplayToLiveRole::NonPrimary` sets the entity Store's
`local_live_tail`, and the terminal is appended under the original index 61.

Allowlisted permanent guest instruction trap inside the body: #66 records an `End` with
`body_execution: Trapped` and `RemoteInternalError`. Physical Store destruction retains the
original `Ctx` for cleanup. Supervisors independent of the caller Store cancel descendants of
the failed parent, preserving selected outcomes and unrelated siblings. Replay re-executes the
trapped body and its recorded host calls, rebuilds shared filesystem effects and partial stdout,
and validates the exact terminal and descendants without repeating completed external effects.
An already-completed stream stays completed even though the structured result fails.
`permanent_tool_guest_trap` excludes typed quota, policy exhaustion, `WorkerOutOfMemory`,
infrastructure and lifecycle failures even when their retry decision is exhausted; those retain
owner recovery. Allocation-dependent `memory.grow` backing refusal returning -1 and leading to
panic remains a separate preexisting nondeterminism limitation, not a universal guarantee.
Owners: `durable_host/entity.rs::{EntityInvocationDurability, drive_access}`,
`durable_host/tool/{mod.rs,operation.rs}`, `worker/instance/mod.rs::{OwnerExecution,
HostedInstance::invoke_scoped}`, `worker/owner_lane.rs`.
Tests: `tests/tool_streaming.rs::{completed_tool_replay_bypasses_current_attachment_memory_pressure,
incomplete_tool_replay_persists_attachment_upgrade_rejection, deterministic_stream_crash_checkpoint_matrix}`.

### 14a. Entity cancellation after a blob write enters its provider

```
#60 AgentInvocationStarted { invocation_id: I }
#61 Start { parent_start_index: 60, ... }   entity tool root
#62 Start { parent_start_index: 61, ... }   serialized blob write
     provider Pending; service task holds original environment lock and quota
     owner fenced; actual component entity and owner Stores destroyed
     #61 and #62 remain incomplete; no invented terminal or delivery
     provider completes; service settles known stock and releases original lock
     owner oplog unchanged by detached service settlement
     ordinary resume and same-key K repair re-enter the incomplete body/call
#63 End { start_index: 62, response: success }
#64 End { start_index: 61, response: tool result }
     host-internal root and serialized blob call have no delivery/discard markers
```

This is a service-owned effect, not a resident Store kept alive for the provider. The completion-first
control instead allows the existing host/entity terminals before fencing. The actual
`ComponentEntityRunner` witness checks both paths, original lock/quota retention through cancellation,
physical entity/owner cleanup and exact known stock. Incomplete effect-before-End repair may repeat
the same object/content put without increasing its stock twice. A later cold replay of completed
history issues no new put. Process loss, partial backend errors and unknown external outcomes retain
their existing ambiguity; this timeline is not an external exactly-once guarantee.
Owners: `services/blob_store.rs`, `durable_host/blobstore/container.rs`,
`durable_host/entity.rs`, `worker/entity_invocation.rs`.
Test: `tests/tool_streaming/durable_entity_blob.rs`.

## 15. Custom durable invocation, crash mid-body

A guest library wraps a block as one logical durable operation with
`golem:durability/durability.begin-custom-durable-invocation`
(`durability.rs::begin_custom_durable_invocation`). Nested host calls inside the block point at the
root via `observational_owner` / `parent_start_index`.

```
#70 Start { fn: custom:my-op }                          root
#71 Start { fn: probe,    observational_owner: 70 }     nested, completed
#72 End   { start_index: 71 }
#73 Start { fn: callback, observational_owner: 70 }     nested, completed
#74 End   { start_index: 73 }
      ✕ crash before the root End
```

Completed root (`End { start_index: 70 }` present): replay returns the recorded root result and the
body does **not** run; every nested entry is consumed as a replay-inert subtree (`cursor/retained.rs::register_replay_inert_subtree_root`).

Incomplete root (as above): the block goes live under the *original* root `Start` #70 and the
**whole body runs again**. The nested calls that had already completed are re-recorded as new
physical `Start`s (#75 probe, #77 callback, `observational_owner = 70`), then the root `End` is
appended. One logical `Start`, one terminal, possibly repeated nested effects — this is the one
ordinary durable path where a completed nested effect legitimately repeats, and the block author
owns its idempotency.
Test: `tests/durability.rs::custom_durability_crash_mid_live_invocation_reexecutes_whole_body`
expects the effect sequence `probe, callback, probe, callback`.

## 16. Dynamic MCP call and ambiguous `-32602`

Admission creates a synthetic native activation that freezes the complete projected tool,
protocol version, binding/digest and exact deployment/import source. Its native body uses the
executor's shared MCP transport and the ordinary derived durable key.

```
#90 Start { fn: mcp/tools-call, WriteRemote, key: derived(#90) }
#91 End   { start_index: 90, response: encoded -32602 }   committed before projection/stdout/401 feedback
#92 Start { fn: mcp/tool-presence, ReadRemote, exact admitted source, forced refresh }
     ✕ quota suspension or crash
```

Replay returns `#91` offline and repairs only the presence read under `#92`; it does not resend
`tools/call`. Completed calls remain recorded. An observed absent
tool maps to `InvalidToolName`; true or a missing observation preserves the protocol ambiguity and
maps to `InvalidInput`. Other MCP `isError` content becomes a custom tool error. Fixed discovery
uses its recorded exact deployment reference, while this dynamic execution uses the full admission
snapshot. Middleware and code-generation acceptance are outside this completed executor path.

## 17. Revert with filesystem snapshots

```
#20 Snapshot { files: p-a }                 periodic record, its upload saves p-a
#21 SnapshotConfirmed { p-a }
#22..#29 invocations
#30 Snapshot { files: p-b }
#31 SnapshotConfirmed { p-b }
#32 Revert { region: 22..=31 }              committed through commit_oplog_and_update_state
```

`reverted_snapshot_names` collects `p-b` from the dropped region, without a name that a live record
outside it uses. Only after the commit of `#32` does `RevertHold::delete_snapshots([p-b])` ask the
clean-up queue to delete it; the queue runs it when the busy count of the agent is 0. The next
start folds the status without the region and restores `p-a`. When the commit of `#32` is refused,
the revert gives `OplogFenced`, deletes nothing, and the caller retries on the new owner.

## 18. Delete of an incarnation

```
remove: cached status, indexes, stream sessions    (derived state first)
remove: oplog delete                                 oplog of fingerprint F gone
          after_oplog_delete(F) → delete_all_snapshots(AgentSnapshots::agent(id, F))
          ✕ crash here leaves the RunningWorkers member (id, F)
remove: RunningWorkers member (id, F)
```

A crash between the oplog delete and the member removal leaves the member. The next recovery scan
finds no oplog for it, requests `delete_all_snapshots` for `(id, F)` first, and then removes the
member. A crash after the member removal and before the store delete ended leaks the repository;
no sweep removes it yet.
