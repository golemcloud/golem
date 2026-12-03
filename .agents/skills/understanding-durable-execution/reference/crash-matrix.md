# Crash-window matrix

"Crash" here means any loss of the resident runtime *on the same executor*: process death,
`Restart` (simulated crash), `Suspend`, eviction, or an executor drop in a test. Reconstruction is
identical in every case: new `Store`, `prepare_instance`, `replay`, publish Live. The
matrix says what the next incarnation does for a crash inside each window and which durable fact
makes that safe.

Resharding and the oplog epoch fence are different: the generation running here does not
reconstruct at all. It is retired (`InterruptKind::ShardLost`) — stopped without writing its
status, dropped here, never restarted — and the executor that now holds the shard runs
`prepare_instance` / `replay` from the committed oplog: the new owner, or this executor
again if the shard came back to it at a higher epoch. See "Resharding and the oplog epoch fence"
below for what that leaves behind.

## Durable host call (`concurrent/call.rs`, `concurrent/delivery.rs`)

The table describes retained entries. An append alone can remain buffered. For durable agents,
both shared start paths commit a `WriteRemote` Start and its preceding history before allowing
the effect. A crash during that commit cannot lose a request that already left the executor.
Other call types can remain buffered until a later barrier. Snapshot calls record nothing.

| Crash window | Oplog shape left behind | Reconstruction behaviour | Durable fact relied on |
|---|---|---|---|
| Before `Start` is appended | nothing | Guest replays to this point and issues the call live for the first time | Guest determinism reaches the same call |
| After `Start`, before the live effect | `Start` only | `ReadLocal`/`ReadRemote`/`WriteLocal`/`WriteRemote` repair the existing `Start`. Explicit protocol children require owner authorization for repair or typed loss; nonresumable resources return typed loss | `DurableFunctionType` and owning protocol |
| After a denied `Start`, before its `End` | `Start` with `denial` | The session appends the pair's denied response as the `End` and returns `Replayed`; the operation never runs and authorization is not checked again | `Start.denial` and the recorded request |
| P3 HTTP response body partly delivered | send `Start`/`End`, consume-body parent `Start`, delivered chunk children | The parent is retained and delivered chunks replay. Without a reconstructable resend, complete with `HttpResponseIncomplete`. Otherwise, after owner readiness the live tail re-sends with `Range: bytes=<delivered>-`; a `206` at that offset or a byte-identical full response continues the stream, anything else ends it with `HttpResponseIncomplete` after the delivered prefix | Owner recovery decision, `resume_recorded_response`, the delivered-bytes digest |
| After the effect, before `End` | `Start` only | Same as above. For external peers this is the ambiguous window: the effect may have happened; the peer must be idempotent | Peer-side idempotency, not Golem |
| After `End`, before guest observation (including a Store unload or executor shutdown that tears the armed delivery token or terminal guard) | `Start`, `End` | `Delivered`/`AtReplayTail`: result withheld until the cursor drains, then delivered live-armed; no re-execution. The tear must not record `CompletionDiscarded` (`TeardownProbe`) | `End` payload |
| After `CompletionDelivered` | `Start`, `End`, marker | `Delivered`: result released at the recorded boundary | Marker position |
| Guest dropped the future before completion | `Start`, `Cancelled { partial }` | `partial: Some` → `Delivered`/`Immediate` for the recorded partial response, without a delivery-marker gate; `partial: None` → `Undelivered`, with no guest value. Resource-drop resolution can be deferred without blocking the guest; actual guest observations must remain unchanged | `Cancelled` entry, not destructor timing |
| Guest dropped the completion after `End` without reading it | `Start`, `End`, `CompletionDiscarded` | `Undelivered`: accessor delivery stays pending; deferred disposal preserves the recorded terminal even when GC or snapshot restoration changes the drop point | Marker, not destructor timing |
| Guest trapped mid-call | `Start` only | Same as "after Start" — trap is never `Cancelled` | `abandon_for_trap` |

Repair never rewinds or discards sibling history. Resolve explicit-child authorization and
protocol readiness before publishing live; terminal refusal abandons replay for failure through
`authoritative_replay_failure`, rather than publishing over sibling history. Typed loss records
an `End` for the original `Start`: HTTP without resend uses `http-response-incomplete`, RDBMS
uses `resource-lost`, and TCP uses `connection-broken`. UDP `ReadRemote` instead re-executes
receive after rebind. Ambient entity lineage grants no protocol-child ownership.

All P3 HTTP methods use `Cancellable` for guest drops: record `Cancelled`, never resend.
Crash-only incomplete sends repair in place while body intake continues during replay resolution,
so a streamed writer cannot deadlock before its next durable call. P2 HTTP is removed.
Guest panic and deterministic traps permanently fail the invocation; generic infrastructure
retry handling is unchanged.

Saga attempts append history rather than rewinding it. After complete compensation, resolve
the semantic `saga` policy with the agent URN, attempt number and error kind. The shared host
evaluator advances the opaque continuation, and durable clocks/timers preserve backoff across
reconstruction. When no rule matches, use the agent default; reject unbounded saga policies.
Count/time/never exhaustion and policy errors return typed failures retaining the original
failure. Partial compensation stops retries and retains both failures. TS, Effect, Scala and Go
compensate catchable failures in reverse order; Rust WASM panic aborts without compensation.
The finite policy bound limits the history that attempts and compensations append. See
`retries.md` for cancellation and SDK details.

Native guest stream reads append one existing `ConsumerItemValue` or `ConsumerTerminal` record
when Wasmtime's per-read observer confirms consumption. The observer reserves its oplog position
synchronously. No extra Start/End or delivery marker is recorded. Guest records remain hints and
satisfy no claim, but reserve their replay position until the observer acknowledges consumption.
Host projections keep take-time journaling and ordinary hint skipping; the consumer discriminant
distinguishes the two uses because source bindings alone do not identify the consuming operation.

| Native read replay window | Oplog shape | Reconstruction behaviour | Durable fact |
|---|---|---|---|
| Host takes an item before guest consumption | No consumer journal record for that read | Re-read the durable source at the offset after the last observed item | The producer journal retains the unobserved item |
| Guest consumes an item or terminal | One guest `ConsumerItemValue` or `ConsumerTerminal` | Retain the reconstructed value until its journal position; only the per-read observer releases the cursor | The journal position is the guest boundary |
| Guest consumes part of a packed byte batch | One guest `ConsumerItemValue` covering only the delivered bytes | Recover the unconsumed remainder by source offset; later reads record their own portions | No take-time batch plus separate marker |
| Guest cancels a pending native read with zero progress | No consumer record for the cancelled transfer | The resident producer retains its receive and prepared observation for the next read; Store loss reconstructs from the last consumed source offset | Native read cancellation does not cancel the durable source |
| Guest cancels a read whose recorded delivery replay cannot retain | Guest consumer observation | Fail with `UnexpectedOplogEntry` and poison the shared cursor; do not discard the recorded value or remain parked | A recorded guest delivery cannot become an unread cancellation |

Native read cancellation does not reconstruct whether the canonical cancellation returned
inline or blocked. Successful cancellation replay across those different return dispositions
is not supported. Cancellation keeps the canonical policy; it is not forced to return blocked.

## Owner lifecycle handoff (`worker/mod.rs`, `worker/invocation_loop.rs`, `services/active_agents/mod.rs`)

The primary Store plus current entity Stores form one resident lifecycle unit. Acceptance queues
the request and advances main's establishment tail in one locked step, then starts independently
owned establishment. The task waits for its predecessor, begins the matching entity fence, notifies
the primary Store and drains fenced bodies. It has no selected-writer join or immutable cause election.
The invocation loop takes the exact request and waits for that request's establishment. Startup
checks the current tail and idle request state before reopening entity admission. The wallet installer
owns the one replay/tool-generation reset. Acceptance and typed notification are not physical release.

| Race or loss window | Required outcome | Identity or synchronization that makes it safe |
|---|---|---|
| `Restart` while an entity body is running or a completed body is reconstructing | Fence new body admission, stop and drain the old primary/entity unit, then reconstruct the original owner invocation and bodies from the owner oplog; do not append a semantic tool failure or charge another semantic retry | Independently owned establishment, exact cached owner, `ActiveAgent::entity_fence_generation`, owner oplog identity |
| Restart queued while the owner is unloaded, waiting for a permit, or already retaining its permit | Process the restart before Store creation; if an exact blocked-start task was captured, cancel and join it without acquiring its permit. A retained permit cannot bypass lifecycle control | Pending-interrupt check, per-request establishment, current-tail/idle-state admission check and canonical wallet installation |
| Explicit terminal interrupt during entity work | Drain the unit and leave the invocation interrupted until an explicit resume; acceptance alone does not prove drainage or physical permit release | Exact accepted request and its establishment, ordinary Store/cleanup joins, exact owner/entity generation checks |
| Old cached owner A retires after replacement B is published under the same `AgentId` | A may finish its own cleanup but cannot remove, fence, reopen, or write lifecycle state for B; B remains usable for a fresh invocation | Concrete cached `Arc<Worker>` identity for removal/fencing; generation-checked entity-admission reopen |
| Executor shutdown while a retained entity callback or Store task is entered | Fence captured oplog generations first; abandon transient entity execution without semantic finalization; join Store destruction and retained callbacks before closing the captured oplog layers | `InvocationLoops` shutdown token/tracker plus exact-generation `OplogShutdownHandle` |
| Delayed retry begins with duplicate resident work notifications queued | Coalesce only the finite pre-teardown prefix; preserve one work hint; leave post-boundary arrivals queued so genuinely new work can shorten the delay | `receiver.len()` boundary, deferred `WorkAvailable`, authoritative interrupt recheck |

## Invocation (`worker/mod.rs`, `durable_host/mod.rs::on_agent_invocation_success`)

| Crash window | Oplog shape | Reconstruction behaviour | Durable fact |
|---|---|---|---|
| Before `PendingAgentInvocation` commits | nothing | Caller was never told "accepted"; retrying with the same key enqueues once | Acceptance returns only after commit |
| After `PendingAgentInvocation`, before `AgentInvocationStarted` | pending hint | Status fold sees the pending invocation; the invocation loop runs it | Status is folded from the oplog (`worker/status.rs`) |
| Mid-invocation | `Started` + prefix of calls | Prefix replays, guest continues live from the tail | Every host input in the prefix is recorded |
| After `AgentInvocationFinished` commits, before waiters are notified | `Finished` | `lookup_invocation_result(invocation_id)` returns the recorded result without running the guest; reconstruction of an invocation that awaits settlement replays it to its return and drains (below) | `CommitLevel::Always` before notification |
| Durable method returned an outer error, before its terminal commits | `Started` + prefix of calls | Replay reconstructs partial state from recorded observations and settles at the natural live tail; completed effects do not repeat | No method outcome is published before its commit |
| After an invocation-local error commits, before waiters are notified | `AgentInvocationFailed { invocation_id, error, start_index: Started, entity_parent_start_index }` | Cold lookup by invocation ID returns the stored failure without guest execution. Instance reconstruction re-executes recorded observations and validates the failure before later work | Positional terminal is not a hint; invocation ID, payload, anchor and parent must match |
| Ephemeral method started but its outcome was lost | `Started` + prefix, no terminal | Observation-only owner rejects resumption; no repair terminal or repeated effect | Ephemeral at-most-once execution, not durable continuation |
| After the export returned, before its result commits | `Started` + prefix of calls | Replay re-runs the method to its return; the result is recorded then, and the background work runs after it | No result is published before its commit |
| Result recorded, background work waits (nothing after `Finished`) | `Finished { awaits_settlement }`, no `Settled` | The status is `Running`, so the restarted executor recovers the agent by itself. Replay re-executes the method to its return from recorded inputs and consumes `Finished` there, without a new result; the background work continues live and appends `Settled` | The agent runs until `AgentInvocationSettled` (`a_restart_while_the_drain_waits_recovers_the_agent_by_itself`, `a_restart_after_the_result_completes_the_pending_background_work`) |
| Inside a background call after the result | `Finished` + background `Start` without terminal | The background call repairs under its own `Start`; its effect happens once | The anchor stays open past `Finished` (`a_restart_inside_a_background_call_completes_it_once`) |
| Trap, interrupt or suspension during the drain | `Finished` + background prefix + `Error`/`Interrupted`/`Suspend` hint | Retry policy or resume reconstructs as above; the method does not run again and the result stays. Give-up fails the agent and the queued invocations; an interrupt fails the queued invocations; neither publishes a failure for the recorded invocation | A failure after the result names no invocation (`a_trap_after_the_result_keeps_the_result`, `an_interrupt_during_the_drain_keeps_the_result`, `a_transient_failure_in_the_drain_is_retried_and_keeps_the_result`) |
| After `AgentInvocationSettled` | `Finished` + background calls + `Settled` | Nothing of the invocation runs again; the next invocation starts | `Settled` closes the replay anchor (`a_restart_after_the_background_work_ended_repeats_nothing`) |
| Spawned store task still active at the terminal of an invocation on the settled path (a method that uses streams, through stream inputs or a stream result, snapshot save or load including a manual update's, an oplog-processor batch or an external-tool invocation) | must not happen | `tail_work.rs` blocks the terminal until no task is active (bounded by `tail_work_settle_timeout`); on an agent that is not serial, a method that uses streams or an external-tool invocation blocks it until none of its own tasks is active or the agent is idle (`InFlightPhase::Draining`) | On this settled path the terminal is the last *positional* entry of the invocation; hints (stream session completion) may follow |

## Durable RPC (`durable_host/rpc/mod.rs`)

| Crash window (caller) | Caller oplog | Reconstruction behaviour | Durable fact |
|---|---|---|---|
| Before caller `Start` | nothing | First dispatch happens on replay-to-live; one key, one target invocation | Key derived from `Start` index |
| After caller `Start`, before target accepted | `Start` | Re-dispatch with same key (`MayExist`); target sees it as new and executes once | Same key |
| After target accepted, before caller `End` | `Start` | Re-dispatch with same key; target's `lookup_invocation_result` attaches to the existing invocation/result | Target `PendingAgentInvocation` |
| After caller `End` | `Start`, `End` | Recorded response returned; no dispatch | `End` payload |
| Incomplete-call repair | Original `Start` | Streaming and non-streaming calls retain the physical `Start` and key; the target reuses its invocation/result | Physical call identity, target invocation/session identity |

| Crash window (target) | Target behaviour | Durable fact |
|---|---|---|
| Durable target before `PendingAgentInvocation` commits | Caller retry re-enqueues once | Acceptance after commit |
| Durable target mid-invocation | Target replays its own prefix and finishes; caller retry attaches | Target oplog |
| Ephemeral target lost after acceptance | Fail-stop: no resumption, same-key retry does not re-execute; caller receives an error, not a duplicate | `reconstructed_ephemeral`, deterministic target ID |

## Snapshots and updates (`durable_host/mod.rs::prepare_instance`, `worker/lifecycle.rs`)

| Crash window | Reconstruction behaviour | Durable fact |
|---|---|---|
| After `PendingUpdate`, before the update runs | `prepare_instance` sees the pending update and starts it | `PendingUpdate` hint |
| A public automatic update reaches the queue head without a strategy | `create_instance` appends the strategy `PendingUpdate` (`update_attempt_index: Some(P)`) from `snapshot_selection::decide_start` and decides again; a crash before the append selects again, a crash after it uses the frozen strategy | Strategy `PendingUpdate` hint |
| Snapshot load or replay fails for a plain automatic update (full replay), also a divergence at a host call or a missing baseline payload | `start_outcome::decide` builds `FailedUpdate` with `UPDATE_REPLAY_FAILED`, `RetryDecision::Immediate`, old revision reconstructed; the agent is not left failed. A store failure of the baseline payload and an out-of-memory trap retry with no `FailedUpdate` | Old oplog is untouched by snapshotting mode |
| Interrupt during the startup replay of a pending automatic update, plain or snapshot-assisted, or during a periodic recovery replay | The status stays the one before the restart. For an idle agent `interrupt_decision` ignores the API interrupt: no `Interrupted` entry, no `FailedUpdate`, and the update completes without a resume. Only a `Running`, `Suspended` or `Retrying` status lets the interrupt through; the replay then writes no `Interrupted` entry, and the invocation loop records the request after the start (`record_retry_interrupt_failure`). A lost shard writes nothing, and the new owner runs the attempt again | Pending update in the status |
| The filesystem snapshot of the selected record of a snapshot-assisted update is lost (`RestoreClass::Lost`), or its application snapshot payload is lost | `FailedUpdate` with `UPDATE_SNAPSHOT_UNAVAILABLE` and `SnapshotFault::Unavailable`; the record is rejected; old revision reconstructed | `FailedUpdate`, rejected index |
| The snapshot-assisted target cannot load the selected record, or the tail diverges | `FailedUpdate` with `UPDATE_SNAPSHOT_INCOMPATIBLE` and `SnapshotFault::Incompatible`; the record is not rejected; the next request for the same target from the same source is a full replay | `FailedUpdate` in the status (`incompatible_before`) |
| Transient failure of a snapshot-assisted attempt (store error, component service unavailable, quota, `RecoveryRequired`, `Interrupted`) | No `FailedUpdate`; the recovery path retries the start with the same frozen record | Strategy `PendingUpdate` hint |
| Automatic snapshot load fails, or its replay suffix diverges, with no pending update | Reject that exact index, return `RetryDecision::Immediate`, and select again: the other usable record, the authoritative baseline, or a full replay; never replay pre-migration history | Fingerprint-scoped set of rejected indexes, merged into storage only after successful preparation and before readiness |
| Automatic snapshot payload download fails, or its filesystem snapshot does not restore | Retry while skipping that record for this startup attempt; successful preparation clears the skip | In-memory unavailable set; no persistent rejection |
| After a `Snapshot` record with a filesystem snapshot name, before its `SnapshotConfirmed` | The record is not usable; the start confirms it when the store holds the whole snapshot, else it uses the previous usable record. A loaded agent that restarts in place for an automatic update without a strategy confirms it the same way before its generation ends | `Snapshot` and `SnapshotConfirmed` hints, the store |
| The initial-file rule finds a conflict at the update point of an automatic update, plain or snapshot-assisted | `FailedUpdate` appended through `start_outcome::decide`, old revision reconstructed; a refused initial-file source (`InitialFileRefused`, below) fails the update too; another filesystem error at the update point retries the start | `FailedUpdate` |
| The initial-file rule finds a conflict at the start of a pending manual update | `start_outcome::decide` gives `FailUpdate` with the message of the conflict, and the start writes it and restarts on the current revision; on a lost shard it writes nothing, and the update stays pending for the new owner; a write of `FailedUpdate` that fails ends the start with its error (a fenced write has already retired the agent) | `FailedUpdate` |
| Manual-update snapshot load fails at the update | `FailedUpdate` appended, old revision reconstructed | `FailedUpdate` |
| The blob storage refuses an initial-file source of the target at the update point (`InitialFileRefused`) | `FailedUpdate` with `UPDATE_BLOB_STORAGE_REFUSED`, no snapshot fault, no record rejected; old revision reconstructed. A transient blob error retries as a recovery with no `FailedUpdate` | The install changed no file before the failed load |
| The filesystem snapshot of a pending manual update is lost, does not restore, or needs filesystem snapshots on this executor | `FailedUpdate` with `UPDATE_SNAPSHOT_UNAVAILABLE`, `UPDATE_SNAPSHOT_RESTORE_FAILED` or `UPDATE_RESTORE_NEEDS_FILESYSTEM_SNAPSHOTS`; old revision reconstructed | `FailedUpdate` |
| The authoritative baseline (promoted manual or snapshot-assisted record) cannot be restored or loaded at a later start | Resume terminates and reports the failure with its underlying cause; a transient cause retries | The authoritative baseline cannot be skipped |
| Replay under the new component diverges | `FailedUpdate` appended with the class `Divergence` and, for an explicit divergence, the `ReplayDivergence` (index, expected and actual call), `RetryDecision::Immediate`, old revision reconstructed; the public oplog and the agent metadata read the expected request from the `Start` at the index | `FailedUpdate`, also after a restart |
| After `SuccessfulUpdate` | New revision loaded on every later reconstruction; automatic snapshots from the old revision fail the revision filter and are ignored | `SuccessfulUpdate`, revision-scoped snapshots |
| `SnapshotBased` update pending across a crash | Save hook already ran and payload is recorded; the new instance must be live at `prepare_instance`, then `finalize_pending_snapshot_update` loads it | Recorded snapshot payload |
| Snapshot requested at an unsafe boundary | Rejected with the blocking `SnapshotBoundaryConditions` reason; never partially taken | Boundary predicate |

## Filesystem snapshot clean-up (`worker/mod.rs` delete and revert, `services/worker.rs` recovery, `services/worker_fork/mod.rs`, `filesystem_snapshot/backend/rustic/repository_namespace`, `filesystem_snapshot/backend/rustic/snapshot_deletion`)

| Crash window | Reconstruction behaviour | Durable fact |
|---|---|---|
| After the oplog delete of a delete, before its `RunningWorkers` removal | The next recovery scan finds the member stale and requests `delete_all_snapshots` before it removes the member | The member names the incarnation |
| After the delete request, after the member removal, before the store delete ends | The repository leaks; no sweep removes it yet | None (an accepted leak of an idle incarnation) |
| A recovery or restart removal of a stale member fails | The member stays, and the next scan requests the delete again | The member |
| A stale-member or revert delete request that a full clean-up queue refuses | Counted as a leaked clean-up. The scan still removes the member, and no later scan asks again; a revert's refused names are the oldest of its region, and count retention or the delete of the agent removes them later | None (an accepted leak) |
| A delete of all snapshots at the bound of the agents with pending work | It evicts the oldest waiting revert names of another agent, counted as a leaked clean-up; count retention or the delete of that agent removes them later. It is itself refused only when no names are left to evict | None (an accepted leak) |
| After a `Revert` commits, before its snapshot delete runs | The names stay. The start uses the status without the region, so the previous baseline. Retention counts the names later | `Revert` entry |
| A revert whose commit is refused | Nothing is deleted. The new owner has the whole history, and the caller retries there | Oplog epoch fence |
| A revert whose append landed with an indeterminate answer, then met the fence | The old owner answers `OplogFenced` and deletes nothing. The new owner has the `Revert`. A count-based retry gives "Stale count-based revert resolution", and the names of the region leak until count retention collects them; an index-based retry deletes them | `Revert` entry in the new owner's oplog |
| A fork attempt before publication | The stage repository leaks; no record names it, and no sweep removes it yet | None |
| A save run whose backup failed while rustic's threads still write | The run cancels its run token, gives its slot back, waits until the threads release its blob files, and answers only after the writes that can still land have landed or cannot land | The late record of the run |

## Replay-to-live (`replay_state/mod.rs`, `durable_host/mod.rs::PendingReplayToLive`)

| Situation | Behaviour | Durable fact |
|---|---|---|
| Cursor exhausted, reconstruction validation pending | Phase `Settling`; `finish_settling_to_live` loops until every `HistoricalReconstruction` fence validates; live effects still refused | Only `CursorTx::finish_primary_settling` publishes the shared flag |
| Non-primary entity store reaches its own tail | Does not wait for the primary: `PendingReplayToLive::finish` (`NonPrimary`) sets its `local_live_tail` after attachment admission; `store_is_live` is per-Store | `ReplayToLiveRole`, `local_live_tail` |
| Awaiter parked on a terminal that never comes | `switch_to_live` wakes it as `Incomplete` (re-execute if allowed) | Replay target index |
| Recorded delivery cannot be reproduced | `delivery_failure` poisons replay; reconstruction fails loudly instead of diverging | Marker semantics |

## Durable streams (`durable_host/durable_stream/mod.rs`, `durable_session.rs`, `stream_bus.rs`)

| Crash window | Oplog shape | Reconstruction behaviour | Durable fact |
|---|---|---|---|
| Producer after committing `StreamItems`, before bus publication | producer: `StreamItems` | Items are already durable; consumers catch up by offset from producer segments | Commit precedes `publish_committed` |
| Producer between guest write and `StreamItems` commit | producer: previous items only | Producer replays and the guest re-drives the write; sequence continues from the last committed `first_sequence` | Guest determinism + committed sequence |
| Host projection after `ConsumerItemValue`, before downstream observation | consumer: host journal record | Journal replays by `consumer_read_ordinal`; the item is delivered once from the journal, not refetched | `consumer_read_ordinal` / `source_offset` |
| Consumer bus reader closed (socket, executor loss) | consumer journal up to last offset | Resubscribe samples high-water under the publication lock; overlap discarded by offset; gap filled from producer segments | Offsets, not connection state |
| Producer deleted and recreated with same `AgentId` | new producer has a new `AgentFingerprint` | Fingerprint checks (`validate_forwarded_mapping`, producer-side `CorruptHistory`) reject the session; the consumer never sees a spliced stream | Fingerprint pinned at registration |
| Caller RPC `End` recorded, stream still draining | caller: `Start`, `End`; journals partial | Recorded RPC result returned; stream resumes by offset from the journals | Result completed stripped of streams |
| Producing invocation ends with streams open | `AgentInvocationFinished` then protocol terminals | Open inputs protocol-cancelled, open outputs protocol-ended with error context, then `Finished`; a later guest terminal is fenced | `authored_by: Protocol` terminal ordering |
| Caller before `CallerAttempt` commit | nothing | `caller_attempt_id` mints once and commits before use | Recorded-before-observed randomness |

## Tool invocations / entity bodies (`durable_host/entity.rs`, `durable_host/tool/`)

| Crash window | Owner oplog shape | Reconstruction behaviour | Durable fact |
|---|---|---|---|
| After discovery/authorization, before entity `Start` | discovery snapshot/authorization `Start`/`End` pairs only | Owner replays the recorded deployment revision and ordered dynamic observations; fixed definitions exact-rehydrate at that revision, with no fresh deployment selection or MCP/OAuth call; `dispatch_tool_call` appends the entity `Start` live (there is no outer `call-tool` `Start`) | Guest determinism reaches the same call |
| After entity `Start`, before body terminal | entity `Start` (+ body's own `Start`/`End` pairs with `parent_start_index`) | `ReplayingIncomplete`: body Store recreated sharing the owner cursor; body's completed calls replay, then the body goes live after `activate_live_attachment_memory_accounting` admits it; terminal appended under the original `Start` | `LeaveIncompleteOnDrop` leaves no fake terminal |
| After body terminal, before the owner observed it | entity `Start` … `End`/`Cancelled` | `ReplayingCompleted`: the body's guest export runs again with its host calls replayed from the owner oplog; recorded terminal released by `drive_access` after reconstruction validates the claim; no repeated external effect | `StartClaim::owned_tool_invocation` |
| Body cancelled live while a `LeaveIncompleteOnDrop` call (such as MCP `tools/call`) was in flight | entity `Start`, the call's `Start` with no terminal, entity `Cancelled` | The body re-runs and claims every recorded call; the in-flight call's resolution waits without repair; the body is aborted after the claims, so the call `Start` stays incomplete and the call is not sent again; later claims and reads of the body wait until the abort | Every record of the body precedes its `Cancelled` (`await_body_records_claimed`, `await_cancelled_body_abort`) |
| Dynamic MCP `tools/call` response committed, before projection/stdout/401 feedback | entity `Start` + MCP `WriteRemote` `Start`/`End` | Completed call replays offline from its encoded response; projection and stdout resume without another remote call; 401 feedback is best-effort and is not replayed as part of the call | Response commit precedes all post-processing |
| MCP returns `-32602`, presence read incomplete or quota-suspended | committed MCP call + incomplete `ReadRemote` presence `Start` | Repair the forced exact-source presence read at its own `Start` without resending `tools/call` | Separate durable presence observation |
| Live attachment memory exhausted during incomplete replay | rejection persisted | The rejection is durable; later replays do not retry admission | `incomplete_tool_replay_persists_attachment_upgrade_rejection` |
| Allowlisted permanent guest instruction trap | entity `End`, `body_execution: Trapped`, `RemoteInternalError` | Re-execute the trapped body and recorded host calls to rebuild shared filesystem effects and partial stdout; validate the exact terminal and descendants without repeating completed external effects | `permanent_tool_guest_trap`; failed parent cancels descendants, preserving selected outcomes and unrelated siblings |
| Typed quota, policy exhaustion, `WorkerOutOfMemory`, infrastructure or lifecycle failure | no isolated trapped terminal | Owner recovery still applies, even when its retry decision is exhausted | A Wasm backtrace alone does not establish guest origin |
| Owner reaches replay tail while a body is still reconstructing | — | `HistoricalReconstruction` fences keep `PendingReplayToLive` closed until every active body validates | `primary_publication_requires_completed_reconstruction_validation`, `incomplete_custom_durability_waits_for_completed_reconstruction` |

## Resharding and the oplog epoch fence (`worker/mod.rs::interrupt_and_retire`, `services/oplog/primary.rs`)

Two triggers retire an agent for its lost shard instead of reconstructing it here: the shard
manager revoking or reassigning the shard (a `RevokeShards` push, or any delivered assignment that
drops the shard or raises its epoch), and a write refused because the epoch this executor asserted
no longer matches storage (`OplogError::Fenced`). Every indexed-storage backend refuses such a
write. A durable agent's primary oplog asserts an epoch, and so do the archive levels the archive
transfer and an ephemeral agent's oplog write through (the blob layer through its manifest); fork
stages do not.

| Crash window | Oplog shape left behind | What happens here | Durable fact relied on |
|---|---|---|---|
| Assignment revoked/reassigned, before any write is attempted | whatever was already committed, plus any buffered entries the stop commits while storage still accepts this executor's epoch | `give_up_matching` retires matching agents through `interrupt_and_retire`; no status blob, checkpoint or recovery-index row is written (`record_retirement` stops the flusher and checkpointer) | `ShardService::check_worker` / the delivered assignment, not the oplog |
| The shard moves before a durable `WriteRemote` Start commits | nothing from this call | The shared start barrier refuses the commit before dispatch; the agent is retired | Direct and accessor start paths await `DurableOnly` before allowing the effect |
| The shard moves after a durable `WriteRemote` Start commits | the Start and preceding guest observations | The effect may run; the new owner repairs the recorded call with the same inputs | Peer deduplication is still required; the oplog fence is not atomic with an external effect |
| A write is attempted after the shard actually moved | nothing new; the attempted batch is refused, not partially written | The refusal is returned (`OplogError::Fenced`), not retried or swallowed; the agent is retired | Epoch asserted inside the storage transaction |
| An earlier attempt of the refused batch ended indeterminate | that attempt's entries, if it landed before the takeover | The refusal is still returned, so the batch is never acknowledged here; the owner replays it like any committed entry | Nothing is acknowledged that the owner cannot see |
| Any later write on the same oplog handle | still nothing new | The fence latches: every later add/commit is refused immediately, without a second storage round trip | The oplog's own latched `OplogFence` |
| An archive transfer is in flight when the shard moves | the new owner's history, untouched: no archive chunk written after its open, no primary prefix trimmed | The transfer's refused append ends it before verification (no fail-stop panic) and before the source trim; a refused trim of the primary or of an archive level removes nothing; either refusal latches the oplog's fence | Every compressed level, the blob layer's manifest and the primary trim assert the epoch recorded at the new owner's open, which precedes its read of the archive watermark |
| The new owner deletes the agent while an older owner's transfer is paused | nothing: the agent's oplog and archive levels are gone | The resumed append is refused because the deletion removed each level's epoch record, so no chunk comes back for the deleted agent | An absent epoch record refuses a write that asserts an epoch |
| A blob archive chunk is stored but its manifest entry is not: answered with a held index, refused, failed without an answer, or a crash in between; or a trim lands and a crash comes before its objects are deleted | an object no manifest lists | An entry that the storage answers with a held index deletes the object it was written for; a refused entry does too unless the manifest lists the object, as it does when the refusal answers a repeat of an append that was stored; an entry whose append failed without an answer may still land, so its object is kept, also when another object is listed for the chunk; after a crash the object stays; no read finds an unlisted object, and deleting the agent removes it | A blob level's chunks are only those its manifest lists, and the manifest is fenced like every archive level |
| An invocation still queued when the retirement runs | unaffected; its `PendingAgentInvocation` stays pending | Failed in memory with a retriable error (`fail_pending_invocations` / `retirement_error`: `ShardingNotReady`), never a cached result | The `PendingAgentInvocation` left pending in the oplog, for the owner to run |
| A deletion step is refused by the fence | whatever the deletion had committed | The attempt fails with `ShardingNotReady` and the generation stays cached in `Deleting` with its completed stages; a retry here is refused at entry, so no remote effect repeats, and stream cleanup confirms the epoch before reaching any other agent, since a re-run elsewhere finds its fenced records already written; the generation is evicted once the shard has left, and the owner finishes the delete | Epoch asserted by the cleanup commits and by the remove, which checks ownership before removing anything and deletes the oplog after everything it can rebuild |
| The owner opens the same agent | the fenced executor's last accepted entries | Ordinary `prepare_instance` / `replay`, from committed history exactly as it was left | Nothing is acknowledged after the fence latched, and no entry is appended or deleted without the asserted epoch |

## Seal, unseal and tombstone GC (`services/oplog/seal/`, `worker/persistence.rs`)

Indexed data presence wins over records. Bare epoch rows are not presence. Staged rows use a synthetic stage key and neither count as target presence nor match target release. A crashed stage can leave only stage-keyed rows, which do not block target creation or publication. Reads revalidate presence and both marker generations around a whole authority attempt; a changed observation retries instead of accepting a release/unseal ABA gap.

A cold marked-present metadata read can use the matching mode and fingerprint's seal status at its `oplog_idx` as a checkpoint-aware baseline, then fold the current suffix. It publishes a rebuilt cache only after a shard ownership check under its existing lifecycle gate. Non-owners and explicit-attempt metadata reads do not publish. Validated owned acquisition synchronously publishes a missing or malformed cache before returning the Worker, with no persisted baseline recorded until publication succeeds. Frozen sealed handles remain read-only. A handoff can overlap a dispatched cache write; cleanup at the incarnation's next seal, unseal or deletion is the accepted bound, not elapsed time. PostgreSQL and SQLite do not enforce cache expiry, and a later transition is not guaranteed.

| Crash window | Durable state | Recovery and invariant |
|---|---|---|
| Rebuilt status publication fails during owned acquisition | Indexed history remains authoritative; the status cache may still be missing or malformed | Construction returns the publication error without exposing a runnable Worker. It retains no successful persisted baseline. A later acquisition retries reconstruction and publication |
| Seal PUT has no verdict, or its listed timestamp bucket ends after its fixed deadline | Indexed authority remains; a late record may appear | Never mark or release on an unknown or inadmissible PUT. A later attempt chooses sequence above every parsed key; readers ignore an inadmissible seal forever |
| Seal record durable, before marker | Indexed data plus record | Indexed authority wins; scans can duplicate across stages but cannot lose the agent |
| Marker written or KV copies partly deleted, before release; release refused | Indexed authority with marker and moved-data record | Rebuild derived caches. KV-first promise and retention reads and rejected-set union fall back to the newest admissible seal of the pinned indexed fingerprint, even above/below a deletion head; reseal merges moved data |
| Release committed, before old-record cleanup | No indexed rows; admissible seal and chunks | Frozen reads write nothing. Durable activation schedules archival then restores atomically; ephemeral response reads never unseal |
| Unseal schedule inserted, before transaction | Sealed agent and ArchiveOplog row | Failed unseal leaves the row; archival on a sealed agent is a no-op |
| Unseal committed, before retention restoration or with reply lost | Restored manifests, presence, epochs and marker generation | Exact transaction retry is idempotent and preserves the generation. The marker supplies each mode's retention pair until CAS-from-absent restoration finishes; an existing KV pair wins. Restore both modes before returning the handle. Promises and rejected snapshots stay in the record |
| Create refused by a sealed record, before bare-claim cleanup | Seal remains authoritative; possible epoch-only row | Reads and listing remain frozen. Guarded cleanup removes only own epoch with no data. A crash can leak that fence until a later release, unseal or GC |
| Delete unsealed stream history but has not completed cascade | Ordinary indexed authority and ArchiveOplog row | Explicit retry finishes deletion; otherwise archival can seal again. Install Deleting under both guards before permitting other admissions; never start an ephemeral guest |
| CollectTombstone scheduled, before fence or tombstone PUT | GC obligation, possibly a bare fence | No tombstone means GC does nothing, including keeping a pre-PUT fence; this crash-only leak is not timed collection |
| Tombstone PUT unknown or committed after its key deadline | Indexed authority remains; collection was scheduled before PUT | The single-attempt PUT never authorizes deletion without an admissible listed key. The deleter removes an invalid key and returns a retryable error; every lister ignores it. A crash can leave an ignored key |
| Admissible tombstone PUT committed, before indexed deletion | Indexed agent still alive, blob head deleted | The delete is not retried automatically after process loss. GC claims the owning fence and atomic whole-agent presence, then checks identity and a fresh listing. Same or unknown indexed incarnation loses only the tombstone; the higher claim fences a paused old deleter. A different live incarnation keeps its data while the old chunks and region are collected |
| Indexed deletion committed, before object cleanup | Tombstone, fence and durable GC row | Frozen absence is authoritative. Late old seal PUTs have bounded validity. A retried old-incarnation delete cannot shadow a recreated head |
| GC crashes during region/chunk cleanup or fence removal | Tombstone and GC row remain | Retry is idempotent; only keys at or below this tombstone and this fingerprint's chunks are removed. Recreated higher records survive |
| GC removed fence, before tombstone removal | Tombstone and GC row remain | Retry claims its current epoch and conditionally removes that exact empty fence, then deletes tombstone last. An old deleter's empty retry requires its exact existing fence and never reinserts it |
| GC completes, before scheduler acknowledgement | No old incarnation keys or fence; action may remain | Redelivery sees no tombstone and succeeds without mutation |

The first GC action is due no earlier than the fixed tombstone deadline + server_commit_bound + 2 × skew_margin. After an admissible publication is listed, deletion schedules again at listed tombstone time + shard_lease_max_ttl + seal_put_timeout + server_commit_bound + 2 × skew_margin. Lease deadlines are send-anchored and clamped; a held shard and expiry are observed together. A paused old owner cannot extend a fixed record deadline. Unseal checks database time; both blob record kinds require listed modification time plus resolution at most their encoded deadline. Only admissible tombstones delimit collection regions. GC's claim rejects higher epochs anywhere and returns unrestricted whole-agent presence atomically; a stale claim deletes nothing and persists retry. Whole-agent deletion takes the advisory lock before epoch checks and deletes every indexed layer atomically, before incarnation chunk cleanup. Neither operation changes protected load paths. The server commit bound remains a deployment assumption. No scan schedules GC; GC removes admissible tombstones, and a deleter may remove its inadmissible publication.

Seal snapshots each mode's optional retention pair (`retained_start`, `revision_before_start`). Absence in both KV and the selected record means full retention. A same-fingerprint merge keeps the greater start with its associated revision independently for each mode. Only after publication and marking can cleanup remove exact snapshotted KV copies. Retention reads consult KV first, then the inner oplog service with the read's existing authority; unmarked indexed presence needs neither a new query nor a LIST. Read-only fallback never recreates a row, and direct frozen-attempt reads enforce the same boundary and Create exception as wrapper reads.

## Oplog-processor plugins (`services/oplog/plugin.rs`)

| Crash window | Recovery |
|---|---|
| Batch sent, plugin not confirmed | `sending_up_to` is not persisted as confirmed; the batch is re-sent with the same deterministic key (`oplog_processor_idempotency_key`: environment, source agent, installation ID, first/last index → UUIDv5), so the processor deduplicates |
| Plugin confirmed, checkpoint not persisted | Same re-send with the same key; `confirmed_up_to` is seeded from `AgentStatusRecord.oplog_processor_checkpoints` on reload |

## External effects (not covered by Golem guarantees)

| Effect | Ambiguous window | What Golem provides | What the application must provide |
|---|---|---|---|
| HTTP request | Between send and `End` | Call-local re-execution policy via `DurableFunctionType`; an `idempotency-key` header derived from the call's own `Start` (`http/policy.rs`, on unless the guest set one) or minted via `golem:api/host.generate-idempotency-key` | A peer that deduplicates on the key; otherwise a safe-to-retry design |
| TCP connection | Any reconstruction | Recreated socket; recorded bytes replay to the guest | Reconnect / resume protocol |
| WebSocket connection | Suspend, restart, or crash | Recorded outcomes replay unchanged; optional third connect parameter defaults to `report-connection-loss`, which terminalizes a reconstructed successful handle with `SessionLost` at live access without a handshake; an explicit `reconnect-automatically` reconnects with the same URL and headers | Reconnect / resume protocol, or supervise a new guest session generation with explicit connect and initialization; loss is not proof an earlier send was undelivered |
| Filesystem, stdio | Any crash | Recorded stream chunks replay; live tail continues | Nothing for replay; effects outside the worker filesystem are the app's problem |
| Key-value / blob store | Between write and `End` | Same as HTTP; writes are re-executable when idempotent by construction | Value-level idempotency for non-idempotent writes |

WebSocket reconstruction policy does not change ordinary live disconnect retries. `close` on a
lost handle returns loss without reconnecting, and drop only releases the resource. An `End`
entry alone does not complete an unfinished scope. Nonresumable operations report typed loss;
they do not erase the connection or neighboring history.
