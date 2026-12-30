---
name: understanding-durable-execution
description: "Explains how the Golem worker executor implements durable execution: oplog recording and deterministic replay, durable host calls and guest completion delivery, the replay-to-live transition, the invocation queue and results, durable RPC exactly-once, streaming invocations and durable streams, tool invocations and entity bodies, snapshots and updates, and interruption, suspension, and reconstruction. Use when changing, reviewing, or debugging golem-worker-executor code or tests that involve replay, oplog entries, crash recovery, idempotency keys, or worker lifecycle."
---

# Understanding Durable Execution

For writing, refactoring or reviewing executor tests, their helpers or runtime test hooks, load `writing-executor-tests` before editing. This skill explains runtime mechanisms; that skill routes to the test-authoring rules.

The worker executor runs WASM agents whose progress survives the loss of the process running
them. Read this guide alongside `golem-worker-executor/src/` and `golem-worker-executor-tests/tests/`; when code
and guide disagree, the code wins and the guide needs a fix. Combined verification of
the instrumentation removal and adapted tests is pending. The scoped `AGENTS.md` files under
`golem-worker-executor/` and `golem-worker-executor-tests/` state the mandatory rules; this skill explains the mechanisms.

Deeper material lives in `reference/`: `timelines.md` (worked oplog timelines), `crash-matrix.md`
(what recovery does for each crash window), `testing-patterns.md` (tests that fail under a wrong
model), `streams.md` (durable streams and streaming invocations), `tools.md` (tool invocations
and entity bodies), `retries.md` (in-function versus trap-based retries), and
`filesystem-inspection.md` (exact-path live reads beside invocations and generation-pinned production).

For tool clients, distinguish native async nested `invoke-and-await` from independent top-level `trigger` and `schedule`. Abandoning a pending nested call cancels its operation; dropping an accepted invocation handle or abandoning its wait only detaches observation. Middleware retains its separate `underlying-tool` and `underlying-invoke-result` operation resources, including explicit `get` and `cancel`. Read `reference/tools.md` for attachment pumping and ownership rules.

## Three axioms

1. **Replay is deterministic by construction.** The guest is a deterministic function of its
   guest-observable host inputs. The executor records every nondeterministic host interaction in
   the oplog and feeds the recorded result back during replay. If a replaying guest asks for a
   different host call than the one recorded next, the executor has a bug (missing recording,
   wrong reconstruction, wrong completion association). It is never "normal nondeterminism".
   The *host* side is not deterministic — completions are tokio futures and finish in varying
   order — but replay reproduces the guest-visible completion order from the recorded
   `CompletionDelivered` markers, so the guest sees the same inputs in the same order.
   Owner: `durable_host/replay_state/claims.rs` (a missing `Start` match while replay is active
   is a strict divergence error, except for a crash prefix whose remaining history belongs
   to other owners; see "Entry ownership". Operator-reverted entries are excluded). The axiom is about
   replaying the *same* execution contract; replaying old history against a changed component
   during an `Automatic` update may legitimately diverge, and that is reported as `FailedUpdate`,
   not tolerated. The error is `UnexpectedOplogEntry` with a `ReplayDivergence`: the oplog index
   of the first divergence, the expected and the actual step, and the identity fields of a host
   call that differ. Every producer names the entry it compared. `FailedUpdate` keeps the
   divergence and a required `failure_class`, which `start_outcome` sets from the problem and the
   `FailureProvenance` of the failure (see `worker/start_outcome/mod.rs::failure_class`).

2. **The resident runtime is disposable.** The Wasmtime `Store`, the worker task, the executor
   process, sockets, channels and subscriptions can vanish while work is pending. Suspension,
   eviction, restart and crash must all be recoverable the same way, on the same executor: throw
   the instance away, build a new `Store`, replay the oplog, continue. Lifecycle hints (`Suspend`,
   `Interrupted`, `Restart`, `SimulatedCrash`, `ResumeRequested`) change status and scheduling
   policy or record who asked for a change, not the recovery mechanism.
   Losing the shard does not reconstruct in place: a durable agent's oplog asserts this
   executor's shard epoch whenever it appends or deletes entries in storage, and once another
   executor holds the shard, the write is refused (`OplogError::Fenced`) instead of accepted. The agent is then *retired for
   its lost shard* (`InterruptKind::ShardLost`): that generation is stopped, dropped from this executor and never
   restarted, and the executor that now holds the shard builds a new `Store` and replays — the
   new owner, or this executor again if the shard came back to it at a higher epoch. See
   "Resharding, revocation and the oplog epoch fence" below and `crash-matrix.md`.
   Owner: `worker/invocation_loop.rs::run` (outer loop: create instance → recover → run →
   suspend/retry) and `durable_host/mod.rs::prepare_instance`.

3. **Durable agent RPC is exactly-once at the logical callee-invocation level.** Dispatch attempts
   (replay, transport retry, incomplete-call repair) share a durable key. An executing target persists one
   invocation and result. A proof-bearing awaited read-only cache hit or follower records an `AwaitedRpcRecord::Observed` receipt with its exact output, not a separate invocation. Other observations persist neither. A trigger
   (`requires_own_record`) skips the cache hit because its handle observes the invocation by ID. Attempts are not executions. Owner:
   `durable_host/rpc/mod.rs`
   (`IdempotencyKeyPosition::derive(start_index)`), `worker/mod.rs::enqueue_worker_invocation_with_effect`
   (`lookup_invocation_result` dedupe before appending `PendingAgentInvocation`).

```diagram
┌──────────────┐ host call ┌──────────────────┐ append ┌──────────────┐
│  live guest  │──────────▶│ durable_host fn  │───────▶│    oplog     │
│  (Store #1)  │◀──────────│ Start…End…Deliver│        │ (persistent) │
└──────────────┘  result   └──────────────────┘        └──────┬───────┘
        ✕ Store #1 disappears (suspend / evict / crash / restart)  │
┌──────────────┐ host call ┌──────────────────┐  read   │
│ replay guest │──────────▶│ claim Start,     │◀────────┘
│  (Store #2)  │◀──────────│ resolve End,     │
└──────────────┘ recorded  │ deliver at marker│
                           └────────┬─────────┘
                    cursor exhausted│ + reconstruction validated
                                    ▼
                           publish Live → new work appends again
```

## Durable versus resident state

| Durable (authoritative) | Resident (disposable, derived) |
|---|---|
| Oplog entries and their payloads (`golem-common/src/base_model/oplog/mod.rs`) | Wasmtime `Store`, instance, linear memory |
| `PendingAgentInvocation` / `AgentInvocationStarted` / `AgentInvocationFinished` / `AgentInvocationSettled` | `Worker.queue: VecDeque<QueuedWorkerInvocation>`, event subscriptions |
| Idempotency keys and recorded invocation results | `hydrated_invocation_results` cache, read-only cache |
| Durable-call `Start`/`End`/`Cancelled` and `CompletionDelivered`/`CompletionDiscarded` markers | `DurableCallSession`, `ReplayableOneshot`, spawned store tasks |
| `PendingUpdate` / `SuccessfulUpdate` / `FailedUpdate`, `Snapshot` hints, snapshot blobs | In-flight update decision, loaded snapshot bytes |
| Validated operator revert/fork cuts and retained history | Replay cursor and runtime handles |
| Agent status **folded from the oplog** (`worker/status.rs`) | Status cache / checkpoints (baselines only) |
| Persisted promises and scheduler actions (`WakeupScheduler`), `RunningWorkers` recovery index | Tokio timers, in-memory wake channels |

The executor resolves metadata by component ID and revision before loading code. It shares loaded code for the same Wasm hash within one engine instance. The executor and compilation service share serialized artifacts by Wasm hash and the Wasmtime artifact fingerprint. Neither cache changes which metadata or deployment a worker uses.

Anything in the right column may be rebuilt from the left column at any time; a design that needs
something from the right column to survive a restart is wrong. Native resources are not preserved.
P3 TCP bind records the selected local address; connect records both endpoints. The per-Store
`SocketEntries` table in `durable_host/sockets/mod.rs` reconstructs these addresses and the stream-taken
flags without binding or connecting natively during replay. A replayed successful connect is `Lost`:
recorded acquisitions still replay, but a new live send or receive acquisition returns `connection-broken`,
even if that direction was already taken. Address getters use the entry; guest-set option getters use
cached effective values. A successful setter invalidates its option cache; the next async getter reads
and caches the native effective value, including OS rounding and buffer limits. Unset option getters
still read the native socket asynchronously; their results are not recorded. Failed connects also reconstruct terminal socket errors. A bound-only TCP
socket has no reserved native port after replay; a new connect or listen returns `connection-broken` rather
than changing that endpoint silently. Drop removes the entry before its resource rep can be reused. P2 TCP
uses the same table: `start-bind` (`WriteLocal`) records the selected local address, `start-connect`
(`WriteLocal`) records its result, and every `finish-connect` result, `would-block` too, is a
`WriteRemote` call with both endpoints. Replay binds and connects nothing natively. A replayed
successful `finish-connect` pushes `LostTcpInputStream` and `LostTcpOutputStream` as children of
the socket, in the native order, so the reps stay the same; their first operation fails with
`connection-reset` (P2 has no `connection-broken`), the next ones report `closed`, and their
pollables are ready at once. A `finish-connect` whose connect started before the reconstruction,
incomplete or not yet finished, completes with `connection-reset`. The native socket of a
replayed entry stays unbound and unconnected, so its pollable is ready at once, and the entry
answers the address getters and the states the native socket no longer holds: `finish-bind` of a
replayed pending bind succeeds once, a replayed bound socket refuses `start-connect` with
`connection-reset` (its recorded endpoint is not a reserved native port), and a replayed pending
bind or connect refuses it with `concurrency-conflict`. Because `start-connect` is a recorded write, the read-only
guard refuses a P2 connect before a poll can drive the native connect. Each P2 TCP stream operation
is a durable call (`durable_host/io/tcp_streams.rs`): reads record the bytes, writes only the result
and the count, so replay neither reads nor sends, and an incomplete call completes with
`connection-reset` on the stand-in. Replayed websocket handles use their connect-time
reconstruction policy under a per-handle coordination gate, so concurrent calls cannot reconnect
one handle twice or replace a terminal session-loss outcome (see
"Concurrency and guest completion delivery"). Durable liveness also needs *rediscovery*: a timed
wake is persisted as a scheduler action before automatic suspension (`worker/suspension.rs::RuntimeStore::drive`,
`WakeupScheduler::sleep_until`), and the shard-keyed `RunningWorkers` index is updated
synchronously so a crash/reshard can enumerate workers with pending work
(`worker/status_flusher.rs`). The status blob cache is an asynchronously flushed baseline only.

Mid-invocation clean checkpoints capture a non-detached status at the committed boundary, then run the existing checkpointer through `WorkerTasks::spawn_metadata` (`worker/persistence.rs::checkpoint_status_mid_invocation`). The caller awaits the task, but storage keeps progressing if the Store stops being polled or the waiter is dropped. Otherwise a suspended Store can retain a database writer that the status actor needs while the invocation loop waits for that actor. Metadata admission refusal skips this best-effort checkpoint without an inline fallback; awaited task panics propagate. Retirement drains admitted metadata before stopping the actors. Checkpoint eligibility, throttling, serialization, deletion and shard-loss guards remain in `StatusCheckpointer`.

Status, clean-checkpoint, invocation-result-index, and durable-stream-index cache namespaces include
the current `Create.instance_id` (`AgentFingerprint`). Readers select them only after resolving the
authoritative `Create` entry, while resident workers carry that fingerprint directly. A delayed
writer from a deleted incarnation therefore cannot mix fields into its replacement's derived state.
These namespaces have a renewable expiry and are rebuilt from the oplog after expiry or cache loss;
metadata compare-and-mutate operations make each multi-field publication atomic. The PostgreSQL
and SQLite key-value backends keep the expiry per namespace (`kv_namespace_expiry`), only for
these four namespaces (`KeyValueStorageNamespace::expires_as_a_whole`), and a periodic sweep
(`storage/keyvalue/mod.rs::run_expiry_sweep_loop`) deletes an expired namespace with its rows.
Resolution keeps no per-agent record: it reads the durable oplog's `Create`, then the ephemeral
one's.
`RunningWorkers` entries also include the fingerprint, so shard recovery admits only the recorded
incarnation and removes only an exact stale member. A member is stale when its agent has no oplog,
or when the oplog of the agent belongs to another incarnation (`stale_reason` in
`services/worker.rs`). The recovery scan (`WorkerService::get_running_workers_in_shards(on_stale)`)
and the restart after it (`WorkerService::remove_if_stale`) request `delete_all_snapshots` for the
dead incarnation of each stale member before they remove the member. A removal that fails leaves
the member, and the next scan requests the delete again. A delete request that a full clean-up
queue refuses is counted as a leaked clean-up: the scan still removes the member, and no later
scan asks again.

Scheduler storage (memory, SQLite and Postgres) acknowledges or renews a lease only when its owner token matches and its deadline is later than the caller-supplied `now`, compared at millisecond precision. Equality is expired. SQL mutations and the memory mutex enforce the owner and expiry checks atomically. A valid renewal cannot shorten the lease or revive an expired one. These are trusted as-of timestamps, not database execution-time checks: a pool wait or process pause after sampling time does not advance the check. The scheduler samples fresh time for each batch, acknowledgement and renewal; batch eligibility advances, but archive follow-ups retain the original tick time. A batch-wide heartbeat renews every claimed action, including work queued behind an agent or the concurrency limit, until its delivery and acknowledgement finish. Each action also renews before starting. A refused or failed renewal cancels only that action's delivery future; it does not cancel an acknowledgement already in progress or discard its storage error. Agent ordering and sibling-lane completion are unchanged. Renewal cannot guarantee survival through a storage stall or process pause longer than the lease. Expiry refusal leaves the action for redelivery and does not undo effects already performed, so scheduling remains at-least-once.

Scheduled `WakeInvocation`, `Resume` and `CompletePromise` actions carry the target's fingerprint and
use `WorkerActivator::enqueue_exact_existing`. It checks identity before cold hydration and
again on the returned worker, covering cached and shared acquisition. Missing or mismatched
incarnations are logged and acknowledged without creation; acquisition, delivery and startup
errors remain retryable. Timer and quota producers capture their resident worker's fingerprint.
Scheduled promise completion acquires that worker, takes the local oplog lifecycle guard,
rechecks the stored identity, and persists/notifies through `complete_without_wakeup`. It releases
the guard before starting the pinned worker, and retries startup even when completion was already
persisted. Duplicate completion notifies with the original stored payload. This guard
serializes local deletion/recreation, not cross-executor promise writes.

A `PromiseId` is `{ agent_id, fingerprint, oplog_idx }`: the creating incarnation's
`AgentFingerprint` (from its initial metadata, for both guest `create-promise` and
`WakeupScheduler::sleep_until`) is part of the ID, of the per-incarnation storage namespace
`KeyValueStorageNamespace::Promise { agent_id, fingerprint }`, and of the webhook ID and its HMAC
input (`AgentWebhookId`). A re-created agent restarts its oplog, so its promises reuse oplog
indexes of the deleted incarnation; an ID of the deleted incarnation finds no entry and gets
`PromiseNotFound`, and awaiting `get-promise-result.get` traps on an ID of another incarnation.
Delete removes the deleted incarnation's promise namespace after its oplog, because promises
cannot be rebuilt from the oplog: a delete that the fence refuses keeps the agent with its
promises, and a crash between the two leaves rows that no live ID reaches. `WorkerService::remove`
holds the agent's lifecycle gate exclusively, and ordinary promise completion
(`PromiseService::complete`) makes its existence check and its result write while it holds the
gate shared (`run_excluding_removal`). On this executor a completion therefore writes before the
removal, which removes its row too, or finds the promise gone; it cannot write a row after the
removal. The gate is not the oplog lifecycle guard: a guest that completes its own promise inside
a host call must not wait for a guard whose holder waits for that guest to stop. Ordinary promise
completion activates only the incarnation that created the promise, through
`enqueue_exact_existing(.., Resume)`, after it releases the gate; it never creates an agent, and a
missing or re-created agent is left alone.

The async guest `complete-promise` import retains its `WriteLocal` call in a Store-owned task. Dropping its guest future does not cancel the completion; the original accessor records delivery or discard. The task captures attribution and activity before yielding and captures authority before admitting remote work. Completed replay uses its recorded result without routing or promise-service calls. Incomplete replay retains its original `Start` and resolves the current owner, capturing live authority if repair must route remotely. First-write-wins, duplicate notification and removal exclusion remain in `PromiseService`.

The async `create-promise` import also retains its `WriteLocal`, non-cancellable call in an attributed Store-owned task. It captures the creating agent and fingerprint before yielding. The original `Start` index determines the promise ID, including on incomplete repair; repair synchronizes live authority before storage creation. Completed replay returns the recorded ID without creating a storage entry. Dropping the guest future discards observation, not the retained creation.

The async `golem:agent/host.create-webhook` import retains its non-cancellable `ReadRemote` call while the deployment lookup waits. Attribution and activity are captured before yielding. Fresh admission authorizes before `Start`; completed and incomplete replay preserve that decision. Completed replay returns the recorded URL without a deployment lookup, and incomplete repair uses the original `Start`. The original accessor records delivery or discard. Dropping the guest future does not cancel registration. URL construction and promise completion remain in their existing services.

The async `golem:agent/host` imports `get-all-agent-types`, `get-agent-type` and `get-agent-type-by-agent-id` capture attribution, activity and environment before yielding. Enumeration and named lookup also capture the owner component revision. A non-cancellable Store-owned task retains each `ReadRemote` lookup and its retries. Completed replay returns the recorded schemas without a provider lookup; incomplete repair keeps the original `Start`. The original accessor encodes schemas and records delivery or discard. Dropping the guest future does not cancel the lookup. SDK-local registration enumeration remains synchronous.

The async `lookup-agent-id` import retains both its type-lookup prelude and its keyed existence read in one attributed Store task. A successful prelude settles without a guest observation marker before the existence `Start`; a typed early result delivers through the prelude at the original accessor. The existence read authorizes View against the resolved owner and checks the stored canonical key without creating an agent. Completed existence replay bypasses the worker service, and incomplete repair keeps the original `Start`. Dropping the guest future abandons observation, not the retained lookup. Preparation errors release owned constructor inputs.

Keyed invocation admission checks fatal agent health inside the status actor's append job, after result-generation validation and before appending the pending entry. Acquiring a worker earlier does not authorize work after its constructor fails. A failed or exited agent refuses new immediate and scheduled methods without writing to its oplog. Generation changes return the caller to same-key result lookup first; recorded outcomes keep precedence. If failed health comes from recovery and a startup attempt is pending, ingress waits for that exact attempt's `WorkerLoaded` result without holding the lifecycle guard, then retries result lookup and admission. It does not wait for queued methods to finish or bypass the serialized health check. Manual updates require the source instance to save a snapshot: dispatch and the serialized admission job refuse them for failed and exited agents before queueing, even with `disable_wakeup`. Dispatch refuses before it fetches the target revision's metadata, so a slow registry or a target that changes the agent's mode does not delay or replace the refusal. An unloaded agent whose failed start left a cached startup error gives the same refusal, not that error, when its repaired status is `Failed` or `Exited`. Error and exit entries that `Worker::add_and_commit_oplog` writes append and commit through the same actor queue, including recovery failures, so a failure queued first is published before manual admission checks health. An invocation rejection (`InvalidRequest` or `PermissionDenied`) appends its error directly, because it does not fail the agent. The status actor never acquires the lifecycle lock. A failed agent can recover with `revert` or an automatic update. Never-live agents refuse manual updates with `AgentNeverLive` before the status policy.

Webhooks and promises of an owner are oplog records (`WebhookCreated`, `PromiseCreated`,
`WebhookClosed`, `PromiseCompleted`, `WebhookGate`), folded into `AgentStatusRecord::{webhooks,
promises, webhook_deliveries, finished_targets}` and one shared `next_webhook_or_promise_number`. A
revert undoes the records in its deleted regions, but their numbers stay used. A delivery whose
start a revert drops never runs and leaves its webhook; one whose finish it drops runs again and
still counts. `webhooks` and `promises` keep only the open targets and the closed or used webhooks
with a queued delivery. A promise finishes at its first send, and a webhook when it is closed or
used and its last delivery left the queue. The finished record moves to `finished_targets`, ordered
by the entry that finished it. A durable owner keeps the latest
`invocation_results.finished_webhooks_and_promises_capacity` of them; an older one leaves the set,
which then reports `evicted`. An ephemeral owner keeps every one. The status keeps each open
webhook, open promise and queued delivery in a split field of its own (`wh:`, `pr:`, `wd:`) and the
finished set in one field, so a status write that changes none of them writes the core only. The
recovery predicate compares `latest_promise_send`, the `PromiseCompleted` entry of the latest first
send, with `suspend_index`. The rebuildable webhook and promise index
(`KeyValueStorageNamespace::AgentWebhookAndPromiseIndex`, one per fingerprint) holds every finished
target of a durable owner. Its catch-up folds the oplog after its covered index in chunks with the
same fold, and fails as expired when the oplog no longer keeps one of these entries other than the
`Create` entry: a fold from the retained start would miss the creation of a target. It carries the
open records to the next chunk in a field of their own (`open`), which a chunk writes only when its
fold can have changed them, and records the close of a used webhook that finished in an earlier
chunk. The `metadata` field holds only the coverage and the revert generation, so a lookup reads
nothing that grows with the open records. A lookup answers only when the index covers the status and has its revert
generation, so a revert resets the index. It goes with the cached status, as the invocation result
index does. A webhook delivery (a `WebhookDelivery` pending invocation) and a promise send enter
only through `Worker::send_to_owner`: it acquires the existing owner pinned to its fingerprint
without creating it, checks a promise value against the schema in its `PromiseCreated` entry, and
runs one status job (`StatusJob::AppendSend`) that checks the record (`send_decision`), appends and
commits with `CommitLevel::Always` before it answers. When the status after the send tracks the
owner for recovery and the current status does not (`send_starts_tracking`), the job adds the owner
to `RunningWorkers` before the append, so a crash between the commit and the index write of the
published status cannot lose the start. A failed index write fails the send before anything is
stored. A send that the status refuses as unknown is answered in `send_to_owner` when the status
evicted a finished record and the number is below the next number and names no open target: from the
recent set, else from the index after one catch-up. An index that is still incomplete after the
catch-up is a transient error, never `UnknownWebhook` or `UnknownPromise`. The send runs in a
`TaskScope` bound to the owner's `WorkerTasks`, so a deletion or a final retirement stops it before
the owner's oplog stops. After the commit it signals a running owner and requests, without awaiting,
the start of a sleeping owner that is not failed. The first send to a promise wins; a later send is
`PromiseAlreadySent` and requests the start again. The fold keeps the index of the `Suspend` entry
of a suspended owner (`suspend_index`), and recovery after a shard assignment starts a suspended
owner with a promise value after it, so a start lost after the commit is not lost for good. A
never-live owner refuses a new send with `AgentNeverLive`. A delivery is deduplicated like keyed
admission: the lookup reads every result of the owner before the upload, a known invocation ID with
the same request appends nothing, another request is an `IdempotencyConflict`, a never-live owner
and the webhook's record refuse a new delivery before its upload, and the job asks for a new lookup
when the result generations changed or another send stored the delivery. A delivery or a promise
value that the job refuses after its upload, whose job fails before its append
(`SendAppendError::NotStored`, such as a failed index write), or whose lifecycle lock fails after
the upload, deletes its upload (`Oplog::delete_raw_payload`); a failed append or commit keeps it
(`SendAppendError::MaybeStored`), because its commit outcome is unknown. Unlike keyed admission, the job does not refuse a failed owner: the send is stored, the
owner stays failed and is not started for it, also by recovery after a shard assignment
(`has_pending_work_to_recover`), and ordinary invocations are still refused. A delivery leaves its
webhook's pending count at its `AgentInvocationFinished` or its `CancelPendingInvocation`; only a
removal of a delivery carries a `removal_reason`. Tests:
`tests/webhooks_and_promises.rs`, `worker/state_actor/report_tests.rs::a_send_is_stored_before_it_is_accepted_and_the_first_promise_send_wins`, `worker/status/tests.rs::a_revert_undoes_webhook_and_promise_records_but_keeps_their_numbers_used`, `worker/status/tests.rs::a_reverted_start_drops_a_delivery_and_a_reverted_finish_keeps_it`, `worker/status/tests.rs::finished_webhooks_and_promises_leave_the_status_for_a_bounded_recent_set`, `worker/status/tests.rs::a_send_starts_recovery_tracking_exactly_when_the_status_after_it_is_tracked`, `services/worker/tests.rs::webhook_and_promise_records_stay_out_of_the_core`, `services/worker/tests.rs::webhook_and_promise_index_resumes_across_chunks_and_keeps_a_later_close`, `services/worker/tests.rs::webhook_and_promise_index_is_rebuilt_after_a_revert`.

Durable scheduling commits `PendingAgentInvocation { not_before }` in the target oplog before
returning acceptance, without starting its guest. Local and remote guest calls use the same target
admission contract, pinned to the activated incarnation. Same-key repair preserves the original
payload and deadline and repairs the deterministic wake. Completed caller replay does no target
lookup. Future entries neither block ready work nor require residency or RunningWorkers membership.
The scheduler stores only a `WakeInvocation` address, fingerprint and key, not another payload.
Delivery requires the scheduled entry still to exist and be due, then starts an unloaded worker or
notifies its resident loop. It never appends another invocation. The recovery index follows status
changes, and the entry was future at the last one, so delivery adds a durable target to
`RunningWorkers` before the start: the wake is acknowledged once the start begins, and a crash
before `AgentInvocationStarted` must still be recovered. Cancellation through the invocation
handle (`golem::rpc::invocation::cancel`, `Rpc::invocation_handle`) authorizes the persisted
starter of the invocation or a caller with the `CancelInvocation` permission. The starter check
compares the immediate principal; for a tool starter it also compares the original principal,
because every user of a tool shares the tool's principal. An anonymous original equals no
principal, so such a tool starter is reached only with management permission. Cancellation
commits pending removal before removing the wake, and shares the instance mutex with the
committed pending-to-started transition. If cancellation wins, selected-but-not-started work is
skipped without executing. The
`CancelPendingInvocation` entry retains the key in invocation-result membership, so a same-key
schedule retry cannot restore the pending entry, even after restart or recent-index eviction.
Result lookup reports cancellation rather than a successful execution. Cancelling an invocation
that is no longer pending does not replace its completed result. If start wins, cancellation
records a cancel request instead (`CancelInvocationOutcome::Requested`). A delayed wake cannot recreate cancelled work.
An ephemeral target is created at schedule time (`create_demand`, then `schedule_invocation`), so
its pending entry is committed like a durable target's. Its first start waits for the due wake; an
ephemeral wake that finds the agent inactive is acknowledged. Ephemeral targets are not in
`RunningWorkers` and the wake is acknowledged once the start begins, so an executor lost before the
start commits `Restart` loses the scheduled invocation, as fail-stop allows. Cancelling a scheduled
invocation on a never-started ephemeral target, through either its handle or the public
cancellation endpoint, also withdraws its constructor reservation under the instance mutex. A later resume or
reconstruction runs neither the constructor nor the cancelled method. Once an ephemeral target's
execution has begun, handle, public and export-stream session cancellation record a cancel
request for its pending method instead of withdrawing it, because withdrawing its one method would
leave a constructor that ran for nothing.
When an owner finishes construction, it registers the wake of every folded future entry
again. Scheduler storage keeps an existing entry for the same schedule id, so this only restores a
wake lost between the pending commit and the wake insert. A cancellation that commits during
construction can leave a registered wake behind; its delivery finds no pending entry and is
acknowledged without effect. A lost wake is not recovered while the target stays unloaded or stays
resident without another construction.

An ephemeral promise wait cannot suspend its agent. Its `ephemeral_max_sleep` deadline counts from the latest wait on that `PromiseHandle`. Older waits recheck the timestamp when their timers fire. Starting a wait on another promise does not extend the deadline. A guest that leaves host waits running and keeps re-awaiting the same promise can accumulate outstanding waits until completion, expiry or interruption.

Two persistence steps matter for every crash window: **append** puts an entry in the oplog
buffer; **commit** makes it recoverable (`commit_oplog_and_update_state(CommitLevel)`). The
buffer is a performance trade-off (no storage round trip per append). `CommitLevel`
(`services/oplog/mod.rs`) says how strict a commit is: `Always` waits for durable storage;
`Deferred` still waits for durable oplogs but lets an ephemeral oplog return after ordered writer
handoff (bounded queue backpressure may wait); `DurableOnly` waits only for durable agents and
remains a no-op for ephemeral agents. Explicit protocol barriers and invocation acceptance still
use their existing storage guarantees; this is not a global weakening of commit semantics.

Successful invocation completion has a narrower contract. It appends
`AgentInvocationFinished`, then waits for the state actor's commit receipt before notifying
waiters. Durable completion uses `Always`, so that receipt follows storage. Ephemeral completion
uses `Deferred`, so its receipt proves ordered writer handoff, not storage. Neither mode waits for
the status fold: the actor retains that fold after acknowledging completion. A later actor-FIFO
status read that requires freshness waits behind the queued fold; the separately persisted status
cache remains asynchronous. Admission and authority jobs continue to await their complete folds,
and the `RunningWorkers` recovery index remains synchronously flushed by the status actor.
The unchanged synchronous `Create` write preserves an ephemeral agent's identity before execution;
after executor loss, that identity reconstructs an observation-only owner, never a fresh execution.

A commit can also be *refused*. A durable agent's primary oplog, opened while this executor holds
the agent's shard, asserts that shard epoch whenever it appends or deletes entries in storage — an
explicit commit, a threshold flush, a deletion — inside the storage transaction. Storage refuses the write with
`OplogError::Fenced` unless the record it holds names that epoch: a newer epoch means another
executor took over, and no record at all refuses too. An append only buffers, so it meets the check when the buffer is committed.
`commit_oplog_and_update_state` and `add_and_commit_oplog` surface the refusal rather than
swallowing it, so a refused `PendingAgentInvocation` commit is not acknowledged as accepted and a
refused `AgentInvocationFinished` commit is not published to waiters. The first refusal latches:
every later add, commit and flush on that handle is refused locally, without reaching storage, a
later prefix drop does nothing, and the agent is retired for its lost shard instead of retried.
The refusal travels as a typed error (`OplogError::Fenced`, `StreamStoreError::Fenced`,
`SessionError::Fenced`, `WorkerExecutorError::OplogFenced`) to whoever acts on it; nothing
re-reads the latch to reinterpret a failure that already happened.

The shared direct and accessor durable-call start paths commit `WriteRemote` with
`CommitLevel::DurableOnly` after appending the actual `Start` and before returning the session
that permits the effect. This preserves preceding guest observations, including random inputs
used in a guest-supplied idempotency key. A refused commit prevents dispatch. The accessor path
releases the owner-wallet boundary before awaiting the commit. Completion still commits the `End`.
Snapshot calls append nothing; the barrier does not force storage for ephemeral agents.
The fence is checked at the commit, not atomically with the external effect: a shard can still
move after a successful commit, so the receiver must deduplicate retries. Socket sends,
DemandStream parents, and RDBMS protocol owners retain their explicit barriers. Oplogs that
assert no epoch are never refused: a handle opened before this executor has an assignment, and
fork stages and their publication. The archive transfer is fenced like the primary oplog (see
"Resharding, revocation and the oplog epoch fence" below), and so is an ephemeral agent's oplog,
which writes only through the compressed archive levels. The blob archive layer is fenced
through an epoch record in indexed storage and reserved chunk keys in blob storage (see "Blob
archive layer" below). One write stays outside the fence: blob uploads of large payloads.

A primary oplog read returns a decode error as `UnreadableOplog`, as an archive read does. A missing, unknown or unsupported codec version never means that an entry is absent. The diagnostic gives the agent ID, the entry index and the decode cause. It does not show the payload. A permanent failure of the agent's own history becomes `OplogFailed`. It fails only the agent of the oplog: the agent records its `Recovery` error and gets the `Failed` status. The stored entries stay as they are. A permanent failure of another agent's history is the error of the call that made the read. A temporary storage failure becomes `RecoveryRequired`, and the agent tries again later. `OplogReadError::is_transient()` is the only rule that separates the two kinds. This is also true during stream-index lineage discovery and scratch refolding. A suffix payload read failure returns typed `UnreadableOplog` instead of triggering full lineage discovery. When a commit report cannot read its missing prefix, it keeps the report watermark and clears the retained batches. The next report reads the whole unreported range, including the explicit commit. When a stream-index cache row does not decode, the reader rebuilds it from the oplog. When another writer wins the publication, the reader takes another snapshot and repairs it if necessary. Status reconstruction discards a cached baseline whose processor delivery snapshot does not decode. An unreadable delivery snapshot in retained oplog history gives `UnreadableOplog` with the index of its checkpoint.

A commit report can fail after storage or ordered writer handoff succeeded. Then the status actor answers the receipt as committed and returns `Unreadable` to the full transaction. Before it returns, it detaches the status and waits until the flusher invalidates its baseline. Admission repairs that status before it checks a key, so a retry cannot append a second `PendingAgentInvocation` for stored work that the failed report did not include. `Fenced` and `ArchiveWrite` refuse the receipt.

On the durable primary oplog, `ReportOnly` reports the earlier commits and does not store the buffered tail. On an ephemeral oplog it returns an empty report.

`AppendInvocationIfVersion` keeps a refusal before storage apart from
`InvocationAppendOutcome::Appended(StoredAppend::Unreported)`, which follows the append and
commit of the job itself. After it releases its guards, the immediate admission owner requests a
normal startup for the stored work and reports the read error. A scheduled admission registers
the wake at the stored deadline instead. Scheduled delivery repairs a detached status before it
decides whether the key is still pending. If the repair fails, the wake stays retryable.

Lazy hydration of a `Finished` result keeps a backend error apart from a corrupt payload, names the requested agent and the terminal index, and leaves the result lazy when it fails. Revert preflight computes its deletion mask before it hydrates retained payloads, including processor delivery snapshots. A corrupt nested delivery in the deleted suffix does not reject a warm revert, but corruption in retained history does. An unreadable outer entry can fail the revert before preflight has a decoded history.

An older invocation result can need the persisted result index to catch up from the oplog. A permanent read failure returns `OplogFailed`. A temporary failure, or an index that is still unavailable, returns `RecoveryRequired`. These are lookup errors, not a recorded failure of the invocation. The invocation loop takes the recovery path of the agent and does not withdraw the queued key as a duplicate. A permanent failure records the `Recovery` error that fails the agent. An unreadable execution configuration in a retained attachment or preparation reports its oplog index and version, not an idempotency conflict. A failed read of a local session ends that stream maintenance pass.

`worker/state_actor/mod.rs::commit_and_update_state` samples the appended tip before its explicit
commit and ignores receipt entries already folded into the published status. Primary/ephemeral
threshold flushes and replica waits commit outside an explicit commit. After such a commit the
primary oplog calls its auto-commit listener (`Oplog::set_auto_commit_listener`, held weakly),
which queues one coalesced `StatusJob::FoldAutoCommits`. That job commits nothing: it folds the
entries returned by `CommitLevel::ReportOnly`, so `status.oplog_idx` follows the committed index
during a long invocation, while a buffered append below the threshold stays invisible until a
commit. The primary oplog keeps the entries of its latest auto commits in memory until that
report, which normally follows at once, up to `oplog.max_retained_auto_commit_batches` batches;
beyond it the report reads the oldest unreported entries back from storage. An ephemeral oplog
calls no listener and reports nothing for `ReportOnly`: ephemeral agents fold at the explicit
commit that ends each invocation. The job wakes the invocation loop only when a field other than the index changed; a
caller of `add_and_commit_oplog_internal` sends its own wakeup after every successful commit,
because the fold of a threshold commit can take its entry first. As the status follows the
oplog, each status-cache write catches up the stream-session and invocation-result indexes over
only the entries since the previous write. Even an empty receipt may still hide a committed
suffix. Ephemeral threshold flushes hand batches to a bounded asynchronous
writer; read snapshots include both handed-off entries and the buffered tail after the persisted
writer watermark. Up to 32 batch receipts are retained for status folding. If that cap creates a
receipt gap, exceptional catch-up forces storage only after the completion receipt has already
acknowledged the caller, then reads the missing range. Otherwise, unless the remaining receipt is
exactly the contiguous suffix after the last published index, the status actor catches up with
`status::try_fold_status_from`: committed storage is read in bounded chunks, external
`StreamSession` payloads are hydrated, and the result is published once. This avoids retaining an
unbounded auto-flushed tail and adds neither oplog entries nor a protocol change. Gap recovery
conservatively invalidates authority snapshots after the fold. This is status reconstruction, not
replay tolerance.

## Agent identity and addressing

An `AgentId` is an RFC 9562 UUIDv8 (`golem-common/src/base_model/agent_id.rs`): the leading 32
bits are the type tag, the per-environment type ID of the agent type (tag 0 is reserved), and the
other 90 bits are H. Every ID comes from one derivation in
`golem-common/src/model/agent/agent_uuid.rs`; a derived H is a SHA-256 prefix over the
derivation's domain tag and its inputs, each variable-length input with a length prefix, and
golden tests pin each one.

| Derivation | H from | Used for |
|---|---|---|
| `AgentId::keyed` | environment, type ID, canonical key text | upsert and keyed create |
| `AgentId::idempotent_create` | environment, type ID, caller scope, idempotency key | external create without a key, from a caller with a scope |
| `AgentId::random` | random | other external creates without a key; forks through the worker service |
| `AgentId::allocated` | environment, type tag, caller ID and fingerprint, call key | create without a key or fork inside an agent; replay allocates the same ID |
| `AgentId::durable_stream_fork` | environment, root ID, fork name (root's tag) | Durable Streams forks |
| `AgentId::imported_phantom` | environment, type ID, stored 1.6 name | reserved for the 1.6 import of agents without a key; no caller yet |
| `AgentId::ephemeral_invocation` / `ephemeral_proxy` / `durable_stream_session` | owner key, constructor, route session | ephemeral instances and `phantomAgent` route sessions only |
| `AgentId::standalone_tool_invocation` | environment, registered tool type ID, invocation UUID | standalone tool owners with the tool's registered type tag |
| `AgentId::random_reserved` | random (reserved tag) | oplog processors only |

Rules that follow from it:

- **The ID is the address.** Every storage layer addresses the agent by its environment and agent
  ID (the indexed oplog by `OwnedAgentId::storage_key`, `{environment}/{agent}`; the blob archive
  by a namespace with the environment and type tag, a directory per agent ID, and in it a
  directory per incarnation, `{agent}/{fingerprint}/`). The shard comes from
  `AgentId::routing_hash` (top 63 bits of H, never the tag). No key → ID table exists, and
  resolving an agent needs no record outside the oplog: it reads the durable oplog first, then the
  ephemeral one. Do not add a record that resolution needs.
- **Resolution** (`worker/target.rs::resolve_target`). A key target canonicalizes the key against
  the implementing component's constructor schema and derives the keyed ID; upsert records
  `CreateRequestKind::GetOrCreate`, keyed create `Exclusive`. An ID target with a constructor
  creates an agent without a key at that pre-allocated ID (`Unkeyed`). An ID target alone only
  reaches an existing agent (`get_exact_existing_suspended`, `get_existing_with_fingerprint`).
  Every key path compares the canonical key stored in `Create` (`ensure_owns_key`) and fails with
  `AgentKeyCollision` rather than act on another key's agent.
- **Incarnations.** A delete frees the address; the next upsert of the same key creates a new
  incarnation at the same ID with a new `AgentFingerprint`. Every stored reference that must not
  reach the successor carries the fingerprint: expected callee fingerprints, `PromiseId` and
  webhook IDs, pinned RPC, scheduled actions, stream sessions, export forks, ETags and session
  tokens.
- **Derived caches are disposable.** The cached status, its checkpoint, the invocation-result
  index and the durable-stream session index are scoped by fingerprint. Archiving removes all four
  once the whole oplog is in the last layer (`worker/persistence.rs` →
  `WorkerService::remove_cached_status`), and the resident flusher and checkpointer write nothing
  until the status changes again; their next write is a full one
  (`AgentStatusFlusher::remove_cached`, `StatusCheckpointer::remove_cached`). A cold read
  (`WorkerService::get`) folds the status from the oplog and writes no status back
  (`GetWorkerMetadataResult::status_is_cached` is false). A cold catch-up of the session index
  still writes it; the namespace expiry removes it. Test:
  `oplog_unreadable.rs::archived_keyed_agents_resolve_by_key_and_by_id_from_their_oplog`.

## Component map

| Area | Files | Responsibility |
|---|---|---|
| Oplog model | `golem-common/src/base_model/oplog/{mod.rs,oplog_macro.rs}` | Entry kinds, `is_hint()`, Start/End pairing rules |
| Replay cursor | `durable_host/replay_state/{mod.rs,cursor.rs,claims.rs}` | Single cursor lock, speculative read vs commit, identity claims, Replaying→Settling→Live |
| Durable calls | `durable_host/concurrent/{mod.rs,call.rs,delivery.rs,replay.rs}` | `DurableCallSession` state machine, drop policies, completion delivery tokens |
| Durability guard | `durable_host/durability.rs` | `begin_durable_function`/`end_durable_function`, `DurableFunctionType`, in-function retry |
| Host context | `durable_host/mod.rs`, `durable_host/recovery.rs` | `prepare_instance`, `replay`, `switch_to_live`, `PendingReplayToLive`, `IdempotencyKeyPosition`, snapshot boundary checks |
| Attribution | `durable_host/attribution.rs` | `InvocationKey`, the task-group hook, Golem's scoped value, arming of export calls |
| Per-invocation state | `durable_host/execution_state.rs` | `Invocations` entries keyed by `InvocationKey`, `InvocationAuthority`, the loop-key fallback |
| Tail work | `durable_host/tail_work.rs` | Keeps store tasks running until no durable work is active before the invocation settles: before `AgentInvocationSettled` after a result recorded at the return, before `AgentInvocationFinished` on the settled path |
| Settlement | `worker/invocation.rs` | `InFlightInvocation` (`step`, `continue_at_return`), `ReturnRecorder`, `run_until_settled`, `run_until_idle`, `run_busy_period`: the result at the export's return, the unbounded drain until the invocation's own work ended or the agent is idle (D8), `AgentInvocationSettled`, then the serial gate until idle on a serial agent; on an agent that is not serial, the busy period drives every invocation in flight in one event-loop run; a serial agent that takes images in flight, or continues an invocation from one, runs the invocation in a busy period of its own, with the serial waits (`wait_alone`) |
| RPC | `durable_host/rpc/mod.rs` | Key derivation, first dispatch vs `MayExist`, replay claims, ephemeral target identity |
| Worker | `worker/{mod.rs,invocation_loop.rs,lifecycle.rs,instance/mod.rs,status.rs}` | Queue persistence, dedupe, interrupt/resume/update decisions, eviction, retry decisions |
| Owner wallet | `worker/owner_wallet.rs`, `worker/instance/mod.rs` | Generation-bound live wallet, recorded replay baseline and shared cursor installation |
| Cut points | `worker/cut_point.rs` | Validates operator cuts; calls recover from the exact retained prefix |
| Durable streams | `durable_host/{durable_stream/mod.rs,durable_session/mod.rs,stream_session.rs,stream_bus.rs,stream_transport.rs,schema_value_stream.rs}` | Producer-oplog stream records, consumer session journal, exactly-once item delivery, protocol terminals |
| Tool invocations | `durable_host/tool/{mod.rs,streams.rs,boundary.rs,operation/mod.rs,attachment.rs}`, `durable_host/entity.rs`, `worker/{entity_slot.rs,owner_lane.rs,entity_invocation.rs,instance/mod.rs}` | Per-admission authorization, inherited invocation scope, pinned middleware plans, typed boundaries, owner-oplog entity bodies, shared replay state, operation settlement |

## Worker lifecycle and reconstruction

Static config defaults are native `SchemaValue` values in each owner declaration's optional `default_value`. Missing metadata differs from a present `SchemaValue::Option { inner: None }`. Validation checks defaults against the owner's shared schema graph and rejects managed defaults. Staging captures defaults below supplied values in ordinary revisioned provisioning config, including direct API staging. `worker/agent_config.rs::effective_agent_config` overlays creation overrides on these stored captures; it never supplies a missing capture from code metadata. Construction and reconstruction use the selected owner component revision; entity Stores use the owner's captured values, not their executable's defaults. Revision updates use the new owner revision's provisioned captures and ignore captures for removed declarations. Retained creation overrides must have equivalent schemas, including absent optional payloads; a value that happens to fit the new type does not make a retype compatible. SDK metadata/reflection must retain defaults, but config reads still use the existing recorded host call and authorization boundary, not an SDK-local fallback.

`WorkerLifecycle` (`worker/lifecycle/state.rs`) owns the private `WorkerInstance` phase under the existing lifecycle mutex. Callers inspect `state()` and use named transitions for initialization, permit admission, Store attempts, stop and deletion; they cannot replace the phase directly. `transition()` lends a phase-specific handle that borrows the lifecycle exclusively. Initialization and permit-admission transitions consume these handles, so callers cannot use a transition from the wrong phase or reuse a completed handle. After releasing and reacquiring the lock, asynchronous permit callbacks still check their attempt identity. Initialization publishes `resolved` only after installing the unloaded outcome and clearing creation provenance. The cell is the lock-free completion boundary; `initialization_request` remains available across construction failures. `Running` owns an invocation loop, not a particular Store: one loop can make several Store attempts. Waiting and running phases each own a required task handle. A failed start leaves a durable agent `Unloaded` with its `startup_failure`: admission returns that error until the next start runs the agent again. An ephemeral agent goes to the separate `Inactive` phase instead (`StartupFailure::new` chooses by agent mode). A reconstructed observation-only agent and every failed ephemeral start enter it; every start and admission returns its error, and only deletion or a cleanup failure replaces it. `EphemeralInvocationState` stays separate: it records which invocation was accepted, so a same-key retry or a result lookup is not permission to execute again.

Stopping retains the existing lock/effect split. `begin_stop` returns an active `StopPhase` containing a consuming phase-specific capability that owns its extracted payload and exclusively borrows its runtime slot. Running and stopping capabilities distinguish invocation-loop and external origins; their methods expose only the corresponding completion or external-stop operation. The private `StopTransition` is not available to callers. Waiting and loop-running completion return `StopCompletion`, which retains task resources through resident waiter resolution. The fallback is installed before awaited effects; cancellation or unwind leaves cleanup failure retained when known, and an `Inactive` agent stays inactive. Phases without a runtime are left unchanged. An invocation-loop stop completes without joining itself. An external stop consumes the running handle, installs `Stopping` and returns `StopResult`; its caller releases the lifecycle lock before joining. Overlapping stops merge cleanup failure before deletion before inactivity before unload, and failing pending live invocations wins over preserving them. Finalization reacquires the lock, resolves resident waiters and then notifies stop waiters. `Deleting` retains its runtime phase and deletion progress. `UnloadCleanup` stays separate because a bounded unload result does not prove final physical cleanup.

`OwnerExecution` installs the replay cursor and live wallet together in `OwnerReplayGeneration`.
Startup seals old append tasks, takes the card boundary, commits the horizon and selects the wallet
baseline before `install_replay_generation_locked` joins prior owner cleanup and begins the new
tool/deferred-admission generation. That installer is the single reset point. The earlier resident
attempt counter does not reset owner execution. After wallet installation succeeds, the loop marks
the owner as started so the next resident receives a new resource-release observation scope,
including when later context construction fails. Lifecycle markers do not use that bookkeeping.

`Worker` (`worker/mod.rs`) receives invocations, persists them, and processes them in order. The
run loop (`worker/invocation_loop.rs::run`) is:

```diagram
┌─────────────────────────────────────────────────────────────────────┐
│ outer loop (one iteration = one instance attempt)                   │
│  monthly admission ──▶ create Store + instance ──▶ prepare_instance │
│    durable agent:  handle PendingUpdate ▸ try snapshot ▸ replay       │
│    ephemeral:      Restart gate, then constructor-only replay       │
│  ──▶ inner loop: pop durable queue, run invocation, persist Finished │
│  ──▶ instance ends (idle / interrupt / trap / suspend)               │
│  ──▶ RetryDecision: Immediate | Delayed | ReacquirePermits | None | TryStop │
└─────────────────────────────────────────────────────────────────────┘
```

Only `prepare_instance` returning `Ok(None)` completes filesystem replay and reconstruction,
activates the resident generation, and enters the inner loop. `Ok(Some(decision))` is an aborted
preparation, including `Some(RetryDecision::None)`. `PreparedAgent::finish` seals that reconstructing
filesystem without drainage and retains the runtime for the ordinary teardown and retry tail.
The unload continuation drops the Store before it drains the sealed filesystem, closes the execution
window, releases the permit, and deletes the filesystem. A P2 output stream can retain a pending
`FilesystemCall` after interruption cancels only its borrowed readiness future; draining replay
with that Store still alive would wait on a call that only Store destruction can detach.
The original retry decision, later interrupt arbitration, ephemeral fail-stop conversion, and
cleanup-failure handling remain in the common tail.

`DurableWorkerCtx::replay` (`durable_host/recovery.rs`) loops `get_oplog_entry_agent_invocation_started`, replays
each recorded invocation through `invoke_observed_and_traced` without pending admission, and when there is no further
`AgentInvocationStarted` it switches to live. Ephemeral owners replay at most one recorded
`AgentInitialization`, and only when their resolved owner is a typed agent. Component-baseline
tool owners instantiate the deployed component but never queue or replay an agent constructor.
Live queued invocations use `invoke_live_observed_and_traced`: it commits the pending-to-started
transition before materializing inputs and returns `None` if admission declines to start. Replay
and snapshot execution return `InvokeResult` directly, which has no not-started variant.
Constructor-only replay covers restarts before the accepted invocation ran. An ephemeral agent
never reconstructs in process once its Store has run: `on_invocation_failure` turns traps that
would restart it into terminal failures and notifies the caller. Any other `Immediate`, `Delayed`,
or `ReacquirePermits` decision reaching the outer loop becomes a terminal interruption plus archive,
without replacing an already published outcome. Unless the invocation qualifies for stopped
settlement, an active `Suspend` also becomes a terminal
`EphemeralCannotSuspend` failure after interrupt acknowledgement and monthly-exhaustion conversion,
so a lowered memory limit or failed monthly monitor cannot leave a method suffix for constructor-only
replay. Monthly capacity exhaustion retains its specific monthly error, and a monthly-policy outage
keeps its `Monthly enforcement unavailable` reason. Idle and pre-method suspension remain safe:
ordinary ephemeral agents keep their outer-loop `TryStop` unchanged. Startup retries before a Store exists
remain unchanged, except that a begun ephemeral agent interrupted by `Restart` or `Jump` before its
Store exists terminates. A started method never runs again live.
Replay starts from the chosen snapshot baseline
(see Snapshots and updates), not necessarily from `OplogIndex::INITIAL`. A new replay generation
scans the replayed range for recovery metadata (delivery markers, guest stream observations and
tool attachment indexes) before it resolves any call. A snapshot start scans only the entries
after the snapshot (`replay_state/cursor.rs::recovery_metadata_floor`): no durable construct
spans a snapshot, so nothing after it refers to metadata before it. A start without a snapshot
replays the whole history and scans it. Interruption kinds
(`Worker::set_interrupting`): `Interrupt` stays interrupted, `Restart` is a simulated crash with
automatic recovery, `Suspend` unloads and resumes on demand — each of these three reconstructs on
this same executor. `ShardLost` does not: it means this executor lost the agent's shard (a
revoked/reassigned shard, or an oplog write refused on the shard epoch), and instead of
reconstructing, that generation is retired — stopped without writing its status, dropped from
this executor and never restarted — and the executor that now holds the shard reconstructs it.

Memory admission compares the larger of measured usage and granted memory with the usable ceiling.
After an idle-then-warm eviction pass reports any reclaimed bytes, it rechecks the atomic reservation
every 10 ms for up to 150 ms, including a final check at the deadline, without another eviction pass.
The cached probe and resident-page release can lag a stop; the eviction tally never grants capacity.
No reclamation adds no wait. Persistent pressure returns to the startup backoff, or a growth refusal.
Cancellation during this observation window owns no new reservation; successful admission returns
its `MemoryGrant` without another await. The window bounds observation after eviction, not eviction
duration or scheduler delay. Owner: `services/active_agents/admission/mod.rs`.

Attachment writes and external durable-stream batches use the same window. A write retains its
reservation across ordinary queue notifications, but terminal, fence and discard changes cancel it.
Stream admission counts against the whole-attempt deadline. After admission returns, the host checks
that deadline before interpreting a grant or refusal and before charging HTTP quota: expired
admission returns `Timeout`, drops any grant and sends no request. Refusal before expiry returns
`Unavailable`.

Eviction (`EvictionClass::{LoadedIdle, WarmRunnable}`) never unloads a worker that is executing or
holds non-durable in-memory work. Memory-pressure eviction owns its entire fence, stop or reopen,
cleanup and restart sequence in an independent task; cancelling admission only stops waiting for it.
The task does not belong to the victim's `WorkerTasks`, which stopping the victim can drain.
`InvocationLoops::spawn_transaction` admits it under the same shutdown gate as worker construction.
Shutdown refuses new transactions and joins admitted ones before draining worker metadata and oplogs.
A `WarmRunnable` eviction starts the worker again in a spawned
task (`stop_if_evictable_with_outcome`): the callers of its pending invocations already started it
and only wait, and the start waits for memory admission. A revert also unloads the agent: it
stops and retires the generation, and keeps pending the invocations that its dropped region did not
start (`calculate_pending_invocations`). After the retirement the revert starts the replacing
generation when that work is due (`AgentStatusRecord::needs_start`, shared with assignment
recovery: a due pending invocation, a pending update, a promise value sent after the `Suspend` of
a suspended agent, or a retained running or retrying invocation, but not a webhook delivery alone
for a failed or exited agent (`has_pending_work_to_recover`); never an ephemeral or `Interrupted` agent, and a never-live agent only for a pending
update). A rejected cut starts it only when the revert stopped active execution, or when a cancel
request was recorded after its `Suspend` (`has_undelivered_cancel_request`). The start runs in
the background behind a scheduled `StartPendingWork` that retries a failed start request. Both
starts check `needs_start` again under the startup instance lock (`Worker::start_for_pending_work`),
so they never resume an agent that was interrupted after the revert. A revert refused before it
stops the agent starts nothing. Test: `revert_runs_the_invocations_it_leaves_pending`.
Ephemeral agents are fail-stop:
`reconstructed_ephemeral` rebuilds only for observation and result lookup, "but the instance must
never be started again" (`worker/mod.rs`, `INACTIVE_EPHEMERAL_AGENT_ERROR`). "Started" is durable:
`Worker::begin_ephemeral_execution` commits a `Restart` entry under the instance mutex before any
guest code runs, and the status fold keeps `ephemeral_execution_begun` set. A restart or jump of a
begun ephemeral agent is terminal. An agent that never began and still holds its constructor
reservation may accept one method if it has none yet (a schedule repair after the target was
created) and may run one accepted scheduled method cold (`never_started_ephemeral_admission`).
Before its scheduled deadline the start decision is `NotDue`, and after cancellation withdrew all
its work it is `Withdrawn`; both fail queued inspection requests instead of keeping them for a later
start. An inspection (filesystem or wallet) never starts an unloaded ephemeral agent that has not
begun and has no due method (`ephemeral_inspection_may_start`): it is refused, because starting it
would run the constructor before a schedule whose commit the caller is still repairing. This is not
a fence: an outside caller that knows the target's ID can still start it in that window (create
with wait, resume, update), and the scheduling caller then traps on the inactive target. A start
requested while a `NotRunnable` start is stopping joins that attempt, so the stop checks the
decision again and starts the worker if its work became due
(`restart_if_ephemeral_start_became_runnable`).

### Monthly admission, interruption, and recovery

Inherit Worker acceptance, typed signals, invocation-loop cleanup and ordinary reconstruction;
record independent defects and unverified combinations separately from the bounded delivery claim.

Monthly policy uses the shared account `AtomicResourceEntry` in `services/resource_limits.rs`.
Registry revisions arrive through the existing refresh path; stale refreshes must not restore
older policy. Admission in `worker/invocation_loop.rs` checks the latest cached capacity before
instance creation, replay resumption, and invocation. Reconstruction must pass those checks too;
a resume or queued invocation cannot bypass an exhausted applicable cap.

`WorkAvailable` and `InternalStatusChanged` are wake notifications, not work reservations. Before
reacquiring an idle concurrent-agent permit, the loop checks resident requests, pending interrupts,
detached status, durable pending work and snapshot policy. A notification whose work already drained
does not reopen a billing window. Detached status still wakes ordinary repair before work selection.
The loaded compute-admission test queues two real readiness requests while the actual Finished
append is withheld by the oplog dependency. An awaited filesystem update joins the earlier
notifications on the same command queue. Check queued-work results and accounting;
this no longer measures the number of execution-window acquisitions.

During guest execution, `Context::ensure_fuel`, the `FuelManagement` implementation in
`workerctx/default.rs`, calls `ensure_monthly_resource_capacity` to check enabled live compute,
then monthly memory and the agent's matching storage class. `worker/instance/mod.rs` calls it from the
existing Wasmtime epoch callback, and `worker/invocation.rs` checks before guest calls. Compute
and memory exhaustion apply account-wide; durable storage applies only to durable agents and
ephemeral storage only to ephemeral agents. Durable exhaustion requests suspension and unload
with `RetryDecision::TryStop`. Ephemeral exhaustion fails the invocation without retry, using
`EphemeralFuelExhausted` for compute or `EphemeralCannotSuspend` for memory/storage. Production
hard-limit execution does not borrow local ephemeral overdraft. Enforcement infrastructure
failure is distinct from exhausted capacity and must not be reported as an ordinary cap hit.

Capacity can return after a UTC month reset, a grant or plan increase above current usage, or
application of an `allowOverage` revision. Subsequent demand uses the same admission and
reconstruction path, not a second recovery system. Mode changes reach running agents through
refresh within five minutes. Idle refresh eligibility reserves one batch interval for the next
scheduled tick, so an account initialized just after a tick does not wait an extra interval.
The batch caches desired per-agent filesystem limits without awaiting a resident invocation's
filesystem-command reply. Each account has one latest-value queue and a serialized consumer that
uses the existing target callback. The Worker invocation loop still owns quota application and its
reply. A pending physical update cannot stop later monthly-policy refreshes or other accounts.
Queued newer limits cannot be overwritten in the cache by an older completion. Failures stay logged
and a later ordinary refresh can retry the same limit. Batch completion does not prove physical
quota application; explicit awaited filesystem-update callers retain their completion/error contract.
Usage attributed to an applied `allowOverage` revision remains eligible for excess billing until
`hardLimit` applies. Registry currently allocates the allowance in revision order rather than exact
cross-executor accrual order during overlapping refreshes. That MVP limitation is tracked in
[GOL-848](https://linear.app/golem-cloud/issue/GOL-848/preserve-chronological-allowance-allocation-across-overlapping-policy).

Memory and storage exports retain measured hard-limit overshoot instead of clipping it to capacity.
Fractional byte-time remains exact across settlements and policy/month cutovers. Overshoot totals
are diagnostics, not a second capacity debit. Billing eligibility is separate from measured usage.
Registry limit requests carry the deployment's existing meter flags; disabled runtime dimensions
skip usage reads and allowance calculations. All-off reads resolve per-agent policy without creating
monthly billing revisions or baselines, and aggregate display does not create runtime billing state.

Registry replies carry delivery acknowledgement separately from monthly-policy availability. A
committed usage update can be acknowledged even when the next policy read fails. The account entry
marks enforcement unavailable without installing the fallback's mode, period or capacity. Admission,
guest checks and the existing monitor report infrastructure failure rather than quota exhaustion.
The entry retains the latest observed policy revision as a floor, so an older reply cannot restore
capacity. Unavailable entries refresh on the next existing batch tick; a valid policy restores
admission without resending acknowledged usage. All-off entries have no monthly availability gate.
Guest-entry, post-instantiation and epoch checks share `worker/invocation.rs::resource_capacity_error`.
Only typed resource exhaustion becomes durable suspension. Infrastructure errors retain their
`AgentError` and retry-policy classification; the epoch boundary preserves raw interruption for a
real suspension.

Fuel keeps the existing prepaid/refund meter. Production Wasmtime call hooks sample the physical
gauge at guest/host boundaries. `FuelUsage` keeps a separate metered gauge that decreases only
while that Store executes live guest code inside an actual guest-body scope. Physical fuel remains
visible in invocation diagnostics. Core instantiation, completed replay and snapshot loading do not
borrow or charge customer fuel. Snapshot saving keeps its existing live accounting.
A remaining prepaid reservation can retain its borrow
revision and month across a transition, with a default remaining batch of 10,000 fuel. Failed Registry
delivery can also lose captured usage; ambiguous additive updates are not blindly resent. Delivery
and customer-credit safety are tracked in
[GOL-847](https://linear.app/golem-cloud/issue/GOL-847/recover-resource-usage-safely-after-registry-delivery-failures).

Disabled meters omit their monthly accounting, caps, overage, and billing. Filesystem metering
controls both storage meters but their amounts and usage remain separate. Per-agent memory and
managed-XFS quota enforcement remain independent; unmanaged storage has no finite per-agent quota.

The single-binary configuration rejects enabled per-agent storage policy without managed XFS,
independently of filesystem billing. Split-service executors reject a finite Registry storage limit
on unaccounted storage instead of silently resolving it to Unlimited. Startup validates this before
filesystem creation. A live limit update uses the same resolver and the existing seal/unload path
on failure. Unlimited policy remains available on unmanaged storage; Registry's finite policy is a
deployment requirement, not permission for an unsupported backend to omit enforcement.

A live invocation still holds its allocated linear memory, GC heap capacity and filesystem stock while waiting for
host I/O. Its live allocations accrue byte-time during these permit-held waits even when no Wasm
executes. The memory meter measures allocated linear-memory bytes plus GC heap capacity, not the configured maximum.
The parked guest itself burns no fuel.

Primary reconstruction consumes its saved memory reservation across all linear-memory and GC heap allocations, including repeated growth during core initialization. Growth beyond the reservation needs physical admission before allocation. Live publication releases unused reservation but preserves capacity for prepared growth; a failed growth releases that excess capacity.

The tracker's `shrink_retained_reservation` shares mechanics, not policy. Publication shrinks only after reconciliation, to allocation or pending growth, then enforces quota before clearing replay flags. Growth failure first rolls back provisional bytes and the failed grant; eligible shrinkage retains the replay floor. Both paths release private guards before callbacks while holding the transition gate, and enforce quota even if no capacity was released. Preparation remains separate: reconciliation invokes quota callbacks before merging pending grants, then InstanceHost shrinks only if the grant was tracked before reconciliation. Keep that captured decision: merging may adopt a controller, and shrinking an inert grant changes its byte count. Shrinking never acquires capacity; pending grants also contribute to reserved bytes.

`LinearMemoryTracker` defines the accounted total for one Store as allocated linear-memory bytes plus GC heap capacity, not reachable objects or process RSS. Retained linear-memory accounting names use this combined quantity; individual Wasmtime linear memories remain distinct. Initial allocations can contribute provisional bytes before success, so the total is not always a fresh physical measurement. Construction starts allocation and its inactive meter at zero. The saved baseline and prepaid reservation are separate inputs; quota protection starts at the reservation before any allocation. Pass replay and historical admission independently: primary reconstruction replays with current admission, while completed and incomplete entity replay use historical admission. Live entities use neither. Test fixtures that model allocated memory must report that allocation through growth or reconciliation, preserving the intended phase and clock.

`LinearMemoryTracker` keeps transition-owned flags, provisional allocations, pending grants and growth-refusal state in `TrackerState`. Allocation reconciliation and replay are independent facts: live publication can precede enumeration, and accounting can start during replay. Mutations lock the shared transition gate, then private state, then the retained grant. State-only readers never acquire the gate. Release private state and grant guards before enqueue/limit callbacks or owner activation; retain the gate across baseline enqueue and accounting activation. Async reservation acquisition releases synchronous guards before awaiting admission and rechecks the required bytes before installation. Cancellation drops partial grants and permits a later activation retry. Atomic allocation, quota and billing observations remain separate; the gate still synchronizes metering and identifies Worker receipts.

The Wasmtime fork preserves limiter `Err` as an immediate trap. Golem returns `Ok(false)` for quota/capacity refusal of growth of a nonempty GC heap, allowing collection and retry; linear memory and the first nonempty GC allocation still return typed errors. Refusal rolls back provisional admission itself: Wasmtime calls no growth-failure callback after `Ok(false)`. The production Auto collector currently selects Copying. This policy does not classify Null collector `AllocationTooLarge` failures as GC OOM, and explicit host heap-growth errors are distinct from guest allocation failures.

The per-Store tracker retains a refusal until another admission attempt, ordinary growth failure, committed growth, instantiation or invocation entry. Terminal `GcHeapOutOfMemory<()>` uses it to distinguish `ExceededMemoryLimit` from `OutOfMemory`; absent a refusal, it is `OutOfMemory`. A guest GC allocation trap exits the component event loop before root completion or settlement, preserving the reason until classification. Primary exports, tool/middleware bodies and core instantiation retain typed memory failures. Collection reclaims objects without reducing allocated capacity. Heap doubling and collector headroom can still reject an allocation whose live bytes are below the plan limit; the limit applies to capacity.

At the replay tail, the tracker synchronously enqueues `MemorySizeReconciled { bytes }` if allocation differs from the saved baseline, and enables subsequent `GrowMemory` recording under the same transition lock. The lifecycle actor orders the absolute reset before later deltas, including growth during reconstruction settlement. `Worker` owns the commit receipts through `MemoryAccounting` in `worker/residency.rs`, keyed by weak references to each tracker's transition identity. Publication and snapshot resets join that tracker's previous receipt before starting another cutover. Cancellation preserves the receipt and a failed commit remains authoritative for that tracker; a replacement Store does not inherit it. Reconciliation runs on an owned task (`MemoryAccounting::reconcile_on_owned_task`): a replaying accessor future that waits for the fair commit mutex could otherwise be granted it while recovery, which holds the Store and so blocks that future's event loop, waits for the same mutex. The task runs to completion after its caller is cancelled and can outlive its Store. It holds a registration of that Store's runtime append fence. The next Store seals the fence and waits for the task before it commits the oplog and fixes its replay horizon, and a revert seals it before it drains the lifecycle actor and reads the tip of the stopped oplog, so a late baseline is committed before the next Store reconciles or the revert cuts, never after. The task runs on the owner's metadata tracker, which the owner joins before it stops its state actors. Receipt ownership retains no tracker or memory grants, and the next reconciliation prunes expired identities. A fresh, already-live primary enables growth recording when finalization enqueues its initial delta and awaits its commit before exposing the instance. Successful snapshot-only recovery and manual snapshot loading reset the baseline after the load, even when the cursor was already live. Snapshot recovery with a replay suffix waits for the normal replay-tail boundary. Both entries are replay-skippable accounting hints, not assertions that GC capacity must match on replay. Completed entity replay retains historical admission; an incomplete entity acquires its own live reservation before continuation.

If accounting starts inside a core initializer, the tracker captures its baseline even when the sample equals the saved baseline and needs no hint. Initializer growth remains unrecorded until enumeration. Final reconciliation records allocation above that sample whether primary live publication has happened or is still pending. Without an accounting sample, replay reconciliation emits no delta and live reconciliation uses the saved startup value. Primary finalization joins the generation's preceding accounting receipt, ends reconciliation once, and enqueues its residual through the lifecycle actor under the tracker transition lock. It retains the final commit receipt before awaiting; retries and forced resets join that receipt rather than repeating the delta, and failed receipts remain authoritative. The actor updates the startup requirement after committing even if the initiating caller was cancelled. Finalization never waits for live publication or native disposal, and entities do not enqueue primary memory hints.

Reconstruction keeps physical admission, the concurrent-agent permit, allocation observations,
per-agent limits and cleanup ownership. Materialization and replay do not start customer byte-time.
`GuestResourceUsageGuard` covers exported guest calls, native bodies and stream drains. Successful
`PendingReplayToLive::finish_at` activates usage only inside such a body. A primary replay tail outside
the body therefore does not bill final filesystem verification. Completed entity replay remains
unbillable; an incomplete entity activates its own memory after its local live admission succeeds,
even while the primary is still replaying. Its activation does not bill primary replay memory.

A filesystem-capable live body activates the generation's current storage stock. An incapable
entity does not. That live stock remains billable through cleanup and permit release; separate blob
stock accounting is unchanged. Entity activation shares the owner's memory-transition lock with
window closure, so a late activation cannot resume a closed or dormant window.

The concurrent-agent permit bounds the billing window but does not itself make replay billable.
Permit release settles and pauses metering
before publishing reclaimable `LoadedIdle` or `WarmRunnable` state. This ends the billable window by
design; it does not mean every cached allocation is physically freed immediately. Released-permit
durable sleep, reclaimable cache time and unloaded time do not accrue memory or storage byte-time.

`worker/monthly_limits/mod.rs` attaches one monitor to an enabled, permit-held execution window. It checks
local capacity on a normal 30-second cadence and on applied Registry updates, settling owner-scoped
byte-time first and reading published fuel reservations without locking the Store. Actual changes
to billable memory also wake the monitor through the memory meter's rate watch. The monitor
subscribes before reading the rate and retains changes across its read/wait gap. Rate changes do
not publish a policy revision. Before each wait,
it settles that usage and wakes earlier when exact remaining monthly memory byte-nanoseconds divided
by the primary runtime's billable allocated linear-memory bytes predicts exhaustion sooner. The
horizon rounds up to a nanosecond; zero allocation, exhausted or inapplicable memory caps retain the
normal cadence, including rejected-stop retries. This owner-rate estimate is not a global account
prediction or a universal interruption deadline. It neither scans other
account owners nor changes Registry refresh cadence. All-off windows have no monthly monitor or
capacity subscription. Window closure invalidates its target and joins the monitor. During unload,
the filesystem drains before its final allocation read. The execution
window then settles and releases its permit before filesystem deletion, as in the existing unload
path. Failed deletion retains its filesystem reservation and explicit repair obligation, not the
closed billing window or execution permit. Repair verifies physical cleanup without reopening or
resettling the closed window. Cleanup failures still prevent startup on that Worker. Physical cleanup
receipts remain unfinished through failed deletion and complete only after verified repair.
Ordinary window close owns the final allocation sample and its existing deadline. There is no
separate frozen-allocation phase. Final-read retry and customer-favoring timeout behavior stay as
in main. A fault published during active-window enforcement remains failed health through close
and verified filesystem deletion; a transient final read alone does not create that retained fault.
Ordinary startup rollback after a window opens uses the same unload path. This does not cover
independent startup panic or cancellation: the filesystem and execution-window Drop fallbacks
have separate physical tasks, and the panic notification does not join them.

Initial idle settlement precedes startup readiness. Monitor panics, lost delivery and settlement
failures survive successful filesystem deletion as `CleanupFailed`; they
neither request immediate reconstruction nor acquire a replacement permit. The monitor treats a
closed lifecycle channel or lost send as an infrastructure error, retains that health, and requests
a cooperative Worker stop. Filesystem observation timeout or failure publishes retained window
health to that same monitor. Missing storage measurement is unavailable, not a zero sample or quota
exhaustion. The existing read remains owned and final allocation/drain work is still joined before
physical release. Known live memory continues accruing during that wait; unavailable storage intervals
do not fabricate measurements. A late successful read does not erase the window's failure.
If status work then panics because the actor has stopped, the invocation
loop retains its resident agent across the borrowed inner-loop failure and runs ordinary unload
without submitting more actor work. Tests in `tests/api/interruption/lifecycle/health.rs` cover initial
settlement, later successful invocations and pending silent TCP. Other panic paths still use the outer
panic boundary.

The monitor has no test-only panic selector or panic token on its target. Native health tests supply
a panicking adapter through the existing weak owner-usage-flusher interface. Initial settlement,
selected-result recording and already-published success need distinct proof boundaries; see
[idle health with distinct success boundaries](reference/testing-patterns.md#idle-health-with-distinct-success-boundaries).
Cleanup, startup refusal and the original error remain strict without changing the monitor's await
graph. The actor case holds the actual Start commit of a later live RPC after observing the
successful allocation result and its real idle release; no idle-close control remains. Monthly monitoring
uses the same ordinary Tokio timer in production and test builds.

Actor-loss tests fail a real positive GrowMemory append through the existing oplog
fixture. Counter.allocate_memory supplies guest allocation; the TCP case uses its
running invocation. The existing entity-fence log can establish stop-path entry,
not physical drainage. Check the lost-actor error, physical deletion, retained failed
health, startup refusal and original invocation records. Execution-lifetime tracing
does not supply generation or permit-acquisition counts. Initial idle precedes guest
execution, so a guest-growth fault cannot establish that initial boundary.

The settlement-loss selector is removed. It previously completed settlement
successfully, then dropped the reply through Worker and window flags. The ordinary ObserverLost
fallback remains. A colocated test faults the actual spawned close task through its existing
MeteringClock dependency, requires the exact error and no successful settlement, and then requires
the same real FIFO contender to acquire capacity. It adds no runtime selector or Worker interface.
Missing acknowledgement alone does not prove that settlement failed or authorize settling again;
this test's known clock fault occurs before settlement.
The native fake reply-drop cells retire with their producer; the native health helper retains its
other exact cleanup and startup assertions. This is not native settlement-task panic coverage.
Earlier library, native, lint, production and browser results are historical;
combined verification after instrumentation removal is pending. The post-success
test uses the real RPC commit boundary described in the linked testing patterns.

A temporary Registry policy outage is an execution failure, not a disposal failure. The monitor
requests the same cooperative stop and retains this error separately from cleanup health. After
successful settlement and physical disposal, the ordinary unloaded-startup path reports the
infrastructure error. A valid policy refresh allows the same cached durable Worker to restart through
ordinary admission and reconstruction. Failed cleanup still prevents startup; policy recovery cannot
erase it. Ephemeral agents remain fail-stop.

Monitor health belongs to the existing monthly window target, as failure data rather than a stop
task. Its first cleanup failure remains authoritative; a policy outage cannot replace it. A failed
monitor join records that same health even after the target closes. Operational policy failure is
consumed separately when the unloaded loop reports it to current waiters. A healthy settlement
therefore does not turn a policy outage into failed cleanup, and policy recovery cannot erase a
real monitor failure. Native filesystem proof/profile gaps remain separate from
monitor-health checks.

Interruption uses main's `InterruptEstablishment`. Queueing moves the tail in the same locked step
that accepts the request. An independently spawned task waits for its predecessor, begins the owner
entity fence, notifies the primary Store, and drains the fenced entities. Requester cancellation does
not cancel this task. Each queued request retains its own establishment, including a Restart followed
by a terminal request. The queue can replace Restart before it is taken, but an earlier establishment
may already have signalled Restart. There is no frozen elected cause or shared publication leader.

The invocation loop takes the exact queued request and waits for its establishment. At an idle permit
wait it drops acquisition before that wait. It keeps deferred commands and filesystem-limit replies. A taken
no-body stop retains its unwritten lifecycle marker through disposal, and the unloaded-stop handler
writes it once. It preserves completed results. If a terminal Interrupt stops a live ephemeral owner
after constructor success but before its accepted method starts, it notifies that pending key through
`store_invocation_failure`. It records no method Started or Finished and leaves constructor success
unchanged. A Restart can leave the same loop waiting without a loaded Store.

Startup uses main's establishment-tail/current-pointer and idle-queue check before reopening entity
admission. The wallet installer remains the sole owner-generation reset. The resident counter records
monthly target identity and marker provenance; it does not fence an earlier driver or reset tool state.
Window close and owner retirement use their existing monitor, metering, filesystem and cleanup joins.
There is no stop-task vector, release successor, admission seal or publication transaction. Settlement
and permit release do not wait on a generic signal-publication phase. A real entered effect or
filesystem drain can still delay their ordinary cleanup owner.

Colocated tests exercise the real queue, establishment predecessor, ready-permit cancellation,
EntityFence drainage, window close and monitor-health operations. Tests for frozen publication,
leader/follower progress and seal/successor ordering retire with those producers. Native tests retain
effects, invocation identity, committed prefixes, exact results and terminals, and physical cleanup.
Their receipt comes from ordinary `ExecutionStatus::Interrupting`, observed in test-side support
while provider or oplog work remains held. No private publication receipt remains on Worker.
Monthly acceptance has no test observation event or collector. Colocated tests exercise
the actual owner/window guard and acceptance result. Native tests apply capacity changes
and check execution status, typed outcomes, accounting, effects and committed history;
they do not infer an exact rejection or private window identity from missing events.

Real pending outcome appends and account-capacity contention exercise teardown without
a private pre-fence pause. Completed-history replay tests hold the exact stored invocation
input at the existing oplog dependency. Its Started/Finished pair and uncached payload
reference come from committed history; no replay flag or cursor is changed. A dependency
hold is not a guest-instruction or native-syscall Pending observation.

Tail tests withhold actual HTTP response bytes and check incomplete chunks, interruption,
accounting, committed prefixes and recovery. No root-completion or resource-producer
observation replaces the deleted instrumentation. Exact active-task counts and private
root/settlement ordering are not native integration guarantees. See
[root completion and live tail ownership](reference/testing-patterns.md#root-completion-and-live-tail-ownership).

An interrupt during initial `WaitingForPermit` queues the ordinary request and signals Loading
subscribers without cancelling the waiting task. Once permits arrive, the invocation loop handles
the request before creating a Store; its receipt does not promise completion before permit grant.
Restart and Jump retain the same start attempt. Deletion and owner retirement still drop the
waiting worker and abort its task. Initial waiting has no monthly execution window; monthly
acceptance requires a Running owner with a held permit. Warm permit reacquisition remains
interruptible in the invocation loop.
If core initialization stops before a prepared Store exists, the invocation-loop-owned Worker
stop acknowledges the published interruption under the lifecycle lock. No Store callback remains
to send that receipt. The real initializer tests in `tests/api/interruption/lifecycle/admission.rs` verify
cleanup and one receipt, durable Suspend and reconstruction, and an ephemeral typed resource
error recorded as Recovery before any guest invocation starts.

The monitor submits a proposal to the existing Worker state actor. Acceptance revalidates the cached
owner, startup attempt, held permit, exact active window, policy status and revision, period, fuel
generation and current exhaustion. The private Worker slot and exact window identity reject targets
from replaced executions.
It queues the same ordinary interruption
and advances the establishment tail before reporting acceptance. Capacity and request-state locks
are released before asynchronous establishment. The invocation loop remains the sole primary-Store
owner. Entity failure selection stays with the existing operation owner; a competing trap or
infrastructure failure does not become a quota error or a fabricated stop-election failure.

For the outer-Running acceptance guard, separate body/native claims and applied capacity versus
physical filesystem completion, read [monthly acceptance proofs](reference/testing-patterns.md#monthly-acceptance-guard-and-applied-capacity).

Ordinary nonterminal unload closes tool/entity admission and drains physical ownership without
electing a synthetic lifecycle failure. The operation owner retains that closed admission separately
from its first selected Trap, Infrastructure or real Lifecycle cause. A later stop during unloaded
OOM backoff can therefore elect its exact accepted kind without clearing the old physical fence,
cleanup or selected invocation outcome. The operation owner keeps its first selected failure.

Monthly acceptance rejects further proposals once a terminal stop is claimed, under the existing
interrupt lock and capacity transaction. The same active window can keep accounting during retirement, but
later ticks or applied updates cannot replace the accepted monthly kind/reason or queue another
terminal demand. This also preserves a claimed user stop. Generic terminal queuing still permits
later deletion. `tests/api/interruption/host/p2/tcp/input/repeated_stop.rs` holds a real outcome writer after
selection, checks tick and changed-resource update rejection, then verifies one terminal, physical
cleanup, durable continuation and ephemeral archival.

Failure classification uses the ordinary `on_invocation_failure` callback. The invocation boundary
already distinguishes a deadline from a typed lifecycle interruption. Failure recording does not
wait for private stop publication, consume a queued lifecycle request, or replace a new failure
candidate with that request. Monthly ephemeral errors map only the exact matching typed interruption;
an independent guest error, timeout or unmatched interruption keeps its boundary classification.
No separate origin enum or origin-specific callback remains. Cleanup errors remain separate from
an unrelated invocation error.
The invocation deadline uses the same configured Tokio timer with and without `test-utils`. There
is no Worker watch channel or forced-expiry setter. Native selection tests leave TCP input silent,
observe the timer's actual typed interrupt and hold the ordinary outcome append before requesting
a later quota stop. Their other cases let quota or success finish first. They require the exact
five-second timeout text and complete committed raw prefix. Prior validation is historical,
not verification of the instrumentation removal.
Before recording a typed interruption, the ordinary failure callback acknowledges only its exact
matching, already-observed terminal request. A different kind or an unobserved queued request is
left untouched. This prevents later monthly observations from replacing an observed stop without
reintroducing publication waiting or changing a timeout's cause.

The monthly body test applies the ordinary callback's pure monthly mapper while holding the actual
stop guard. A deadline remains unchanged and the queued stop retains its own exact cause.
Admission has no test-only pause. Real Worker selection tests retain actual timer expiry, storage
append backpressure, effect/key/raw-prefix assertions and ordinary reconstruction. Their queued-work
window is not a pre-admission timing claim. The retained startup, health and permit-wait changes have
concrete monthly admission or cleanup dependencies, not a stronger quota/completion ordering rule.

After guest success, the invocation loop uses the ordinary `Interrupts::claim_pending_terminal`
check before success finalization. A queued terminal waits for its own establishment and takes the
existing failure path, as in main. Once that boundary permits success, its recorder
does not recheck or consume a later stop or turn the result into a quota error. Finalization
commits `AgentInvocationFinished` before notifying waiters; a result recorded at the export's
return drains the required durable work afterwards, before `AgentInvocationSettled`.
Colocated tests exercise the actual terminal check; native callback/persistence tests retain the
effect, key, committed-prefix, terminal, cleanup and reconstruction guarantees.

There is no `SelectedInvocationOutcome`, private writer receipt, writer-loss verdict or Worker result
slot. The ordinary invocation loop and callbacks own result writing. Stop signalling may overlap a
pending terminal append; invocation result notification still follows the existing commit receipt.
Durable success uses `Always`; ephemeral success uses `Deferred` without waiting for status folding.
A refused write publishes no result, and ShardLost retirement still joins physical cleanup before
removing the exact old generation. No replacement result arbiter or writer registry is installed.

Invocation exit reads FIFO-folded status before recording a retry interruption. Only Running or
Retrying still needs a failure callback. Failed, automatically suspended or completed work must not
run that callback again because a later stop arrived. Native guest-failure and deadline cases
require exact single invocation outcomes, not another quota error. A later unloaded stop can append
its ordinary Suspend hint after the automatic callback's Suspend; it does not run that callback or
replace an invocation result. A stop already consumed at invocation exit does not become a second
unloaded demand; the pending-Suspend append case still checks one hint and one receipt.

`tests/api/fenced_outcome.rs` keeps its exact refused-prefix, physical-release, removal and regrant
checks through the real oplog dependency. Selection and host completion cases retain result/effect/
key/history and ordinary reconstruction, but no longer require raw stop signalling to wait for the
callback's commit. The idle-after-success observer and private pending/committed-writer projections
are removed with their protocol. Setup uses actual invocation completion and execution-permit release.
The general stop protocol is removed. Monthly
monitoring uses ordinary timers; test-side observations do not own result or cleanup transitions.

The default 10 ms epoch increment still does not wake pending host futures. Real silent-TCP tests
cover monthly-memory detection by both the local tick and applied Registry update, cooperative
socket closure, durable reconstruction and ephemeral resource failure. The P2 TCP input
`subscribe().block()` tests in `tests/api/interruption/host/p2/tcp/poll.rs` cover memory, prepaid compute and
mode-matching managed-XFS storage in both modes. They verify physical unload and permit release
before peer readiness, then repair the original poll Start for durable agents. Storage cases write
and sync a real allocation and run in the privileged managed-XFS suite. These tests do not establish a
bound for other host waits; preserve the permit-owned billing window.

`NativeIoWait` uses the same `InterruptSources` subscription as
`DurableWorkerCtx::create_interrupt_signal`: it subscribes before checking invocation and tail-work
deadlines and settled owner failure, then also observes entity cancellation. A deadline can leave
`ExecutionStatus` Running, so its latch is required for a late subscriber. Replay never drives a
native P2 connect: a recorded-ready `poll` or `ready` returns its recorded result, and the socket
of a replayed connect has no native connect future.
`tests/api/interruption/host/p2/tcp/poll.rs` keeps the TCP peer silent after connect
reconstruction, then applies a second monthly stop. It retains the original connect poll and ready
terminals and incomplete input Start, checks observable cleanup and accounting,
and recovers the same invocation key. These observations do not prove the native poll state
or private window identity. Its immediate post-close flush
does not establish an elapsed billing interval. The colocated production-window test
`closed_owner_window_does_not_accrue_over_known_metering_intervals` advances the existing MeteringClock
after physical permit release, retains allocated memory and the same owner/meter, and asserts no
memory or mode-specific storage accrual and no filesystem resampling over known intervals.

Native socket deletion requires all pollable children to be dropped first. Replay does not
revalidate HTTP, UDP or TCP pollables. Exported P2 `pollable.ready` remains a nonblocking
live probe, as verified by `tests/api/p2_ready.rs`.

### Primary DB/KV completion before stop

An accepted stop does not cancel already-entered primary DB/KV backend work. A completed success
or final error keeps its required durable completion and cleanup under their existing owners before
guest execution observes the typed stop. Eligible retry-delay interruption remains unchanged. It can leave
`Start` incomplete, without a fabricated `End` or `Cancelled`. Not every entered import must produce
a terminal record. The current call is not the whole guest invocation or open transaction. An
unstarted commit is not required, but an already-entered commit or rollback keeps its required
finalization.

`tests/api/interruption/host/db_kv.rs` witnesses serialized KV set and scripted PostgreSQL execute
in both agent modes, plus an entered durable commit with awaited cleanup. The tests hold the
provider through stop acceptance, then verify its effect and completion before physical release.
Enabled byte-time continues while the concurrent-agent permit is held and stops through its
existing window closure. Durable recovery passes admission and reconstructs the same invocation
key without repeating recorded completed effects. Ephemeral failure remains terminal; a fresh
invocation can use the released capacity.

A provider, transaction finalizer or pre-release cleanup that never finishes can retain the runtime
and permit indefinitely. Later filesystem deletion or repair does not reopen a closed window.
Enabled metering and accounting continue until the existing window closes. Only excess
under the applied `allowOverage` revision is billable. Earlier `hardLimit` usage never becomes billable
retrospectively. These witnesses observe accounting deltas, not overage charges. They do not prove
every SQL/KV operation, pending entity-provider survival, concurrent P3 sibling completion, stop
before every next import, or external exactly-once effects. They assert lifecycle, accounting and
effects, not release-metric attribution.

### Observing physical release

When interpreting stop latency, unfinished cleanup or retained failure, the existing Prometheus
registry reports owner facts; metrics do not own interruption, cleanup, billing or recovery.
Acceptance and signal publication are not physical release. Observe the end of primary execution,
actual Store destruction, reservation return, filesystem drain/deletion and permit Drop separately.
Billing closes before the existing permit release. Store destruction does not prove OS page
reclamation, and a retained MemoryGrant keeps its receipt and end-to-end interval unfinished.

Duration histograms contain only completed endpoints. Unfinished counts and oldest ages retain
pending or failed receipts; collection advances age without another timer, including with billing
disabled. A deadline or dropped observer does not complete a receipt. `released_with_failure`
records physical completion with retained failed health, not successful cleanup. Repair does not
erase failure history. Stage series count receipts, while `end_to_end` counts intervals; do not
sum them as a worker count. The host-exit histogram covers only entered `p3_tcp_receive` drivers,
not DB/KV calls. Histogram boundaries are not release deadlines, and the metrics define no
global quota-detection timestamp or universal release bound.

Metric labels aggregate process-local observations without account or invocation IDs. A shared
process's cause/stage delta alone cannot attribute an event to a particular invocation when other
work can update the same series. Use an existing isolated registry attached to real owners for
attributable owner tests; keep that evidence distinct from real-Worker DB/KV composition.

### Native wait verification

Native waits have no dedicated tracing wrapper, window/permit tracing receipts or
test collector. Keep functional `NativeIoWait` cancellation and the operational
permit-held eviction flag. Existing release Prometheus metrics and invocation-result,
scheduler and entity-fence logging remain; they are not a replacement observation protocol.

Use dependency/peer boundaries, execution APIs, results, oplog records and accounting
for integration tests. An open Start, quiet peer or guest promise does not prove exact
native Pending, resource creation, reader-lock ordering or a private window identity.
Test precise polling and ownership on existing colocated primitives. Preserve main's
preexisting clock gate; do not add instrumentation to recover removed assertions.
Read [native wait verification boundaries](../../../golem-worker-executor/native-wait-tracing.md)
and [native wait observations](reference/testing-patterns.md#native-wait-observations-without-worker-hooks).

### Blobstore and filesystem guest observation

`keyvalue.cache.vacancy.vacancy-fill` asynchronously acquires an outgoing value through a separate ReadLocal admission and its existing cancellable WriteRemote operation. It retains the vacancy's original permit without a new authorization decision. The vacancy is claimed before yielding and never becomes available again after cancellation; a retained claim, not a resource-table rep, marks the operation started. The outgoing value starts without a session. Only actual admission delivery transfers the operation session to it, before acknowledging delivery. Constructing or discarding an undelivered outgoing value therefore writes nothing. After delivery, dropping the outgoing value snapshots its body and runs the existing fill task, including a genuinely empty value. Acquisition alone writes nothing. Reconstruction preserves admission observation and reuses the original fill Start; completed replay performs no provider write. This changes neither liveness nor revocation, TTL or retry policy.

`keyvalue.cache.get`, `keyvalue.cache.exists`, `keyvalue.cache.set`, `keyvalue.cache.get-or-set` and `keyvalue.cache.delete` admit asynchronously and return future-result resources. Their shared retained preparation captures the invocation and starts a separate ReadLocal admission call before authorizing the cache key and starting the cancellable operation: Read/ReadRemote for get and exists, Write/WriteRemote for set, both Read and Write/ReadRemote for get-or-set, Delete/WriteRemote for delete. Set snapshots bytes and length under the same body read lock before awaiting; extending or dropping the outgoing value afterward cannot change the captured write. The admission End and delivery marker record when the guest receives the resource; replay must reproduce that boundary before returning it. Only the resource's independently async getter calls storage, with one provider attempt and unchanged TTL behavior. Get-or-set returns occupied bytes, including empty bytes, or a vacancy that retains the original authorization permit for fill. Reconstruction recreates the vacancy without another provider read and preserves the existing fill and revocation policy. Dropping an acquisition or an unused resource cancels the operation without a provider call; dropping a pending getter disposes its provider, not a write or delete that already happened. Abandoning a published admission preserves its End and records discard, not a competing cancellation. Store teardown leaves unfinished work for repair rather than recording guest abandonment. Recovery reuses the admission and operation Starts that persisted; incomplete set or delete repair may repeat its effect. Completed replay returns the recorded optional bytes, bool or unit without calling storage. Cache denials retain their existing unprefixed trace.

`keyvalue.eventual-batch.delete-many` is an async retained WriteRemote mutation. It captures the ordered keys, including duplicates, and authorizes Delete on every key before entering storage. Empty input still records a call and enters the provider. Its attributed continuation retains authorization, Start, provider work, contextual retries and End after the guest stops waiting. Successful live metrics count requested positions, including absent keys and duplicates; completed replay repeats neither storage nor metrics. Store loss leaves an incomplete call for repair under its original Start, which may repeat effects and adds no atomicity guarantee. Live and repaired denials preserve the raw prefixed trace. Delivery admission and error-resource construction use the original accessor.

`keyvalue.eventual-batch.set-many` is an async retained WriteRemote mutation. Before its first await, it snapshots each input position's already-consumed body bytes. Ordered keys, duplicates, request lengths, retry input and successful metrics come from that same snapshot. It authorizes Write on every key before any provider attempt. Empty batches still record a call and enter storage. Its attributed continuation retains authorization, Start, provider work, contextual retries and End after the guest drops observation. Completed replay repeats neither storage nor metrics; incomplete repair retains the original Start and may repeat writes. It adds no atomicity or rollback guarantee. Live and repaired denials retain the raw prefixed trace. The original accessor admits delivery before constructing an error resource.

`keyvalue.eventual-batch.keys` is an async cancellable ReadRemote import. It authorizes List on the bucket, not Read on each returned key. Provider waits and contextual retry backoff release the Store. Guest cancellation disposes the provider or retry wait; Store loss leaves the original Start incomplete for repair. The live provider vector is not sorted or deduplicated. Completed replay returns that recorded vector without entering storage again. Original-accessor delivery admission precedes returning the keys or constructing an error resource. Live and repaired denials preserve the raw prefixed trace.

`keyvalue.eventual-batch.get-many` is an async cancellable ReadRemote import. It preserves the ordered keys, including duplicates, and authorizes Read on every key before entering storage. Empty input still records a call and enters the provider. Retries reuse the same owned keys and Start. Guest cancellation disposes the provider or retry wait; Store loss leaves the Start incomplete for repair. Completed replay uses recorded values without another provider call. After delivery admission, each present position receives its own consumable incoming-value resource, including duplicate keys and empty bytes; missing positions remain absent. Live and repaired denials preserve the raw error trace.

`keyvalue.eventual.exists` and `keyvalue.eventual.get` are async accessor reads. They capture the bucket name, key and invocation identity before awaiting authorization or storage. Provider waits and contextual retry backoff release the Store. Guest cancellation disposes the pending read and records `Cancelled`; executor interruption leaves the original `Start` incomplete for repair. Completed replay does not query storage or authorize again. Live refusal and incomplete denied-Start repair keep the `key-value permission denied: ` prefix. Exists retains its debug-formatted error trace; get retains the raw trace. Get records exact bytes and distinguishes a missing value from a present empty value. Incoming-value and error resources are constructed only after delivery admission, before terminal observation is armed. The fully materialized get result needs no retained storage permit.

`keyvalue.eventual.set` is an async retained mutation. It snapshots the outgoing value's already-consumed bytes once before awaiting or spawning. That snapshot supplies the request length, denied-call length, provider attempts and successful write metrics. The attributed continuation retains authorization, Start, storage, contextual retries and End after the guest stops waiting. Completed replay repeats neither storage nor metrics. Physical Store loss can leave an incomplete WriteRemote call, which reconstruction repairs under its original Start. Live and repaired denials keep the raw `key-value permission denied: ` trace. The original accessor admits delivery before constructing an error resource and arming observation.

`keyvalue.eventual.delete` captures the bucket name, key and invocation identity before awaiting. Its attributed continuation retains authorization, Start, provider work, contextual retries and End after the guest stops waiting. Successful live deletion records one deleted object even when the key was absent, as before; completed replay repeats neither storage nor metrics. Physical Store loss can leave an incomplete WriteRemote call, which reconstruction repairs under its original Start. Live and repaired denials preserve the raw `key-value permission denied: ` trace. Delivery admission and error-resource construction use the original accessor.

The blobstore reads `container-exists`, `get-container`, `container.has-object`, `container.object-info`, `container.get-data` and `container.list-objects` are async accessor imports. Authorization, provider waits and retry backoff release the Store, so sibling invocations can finish while a read is pending. Guest cancellation drops its provider future and records `Cancelled`; executor interruption leaves its `Start` incomplete for reconstruction. Completed replay consumes its recorded result without reading storage. An incomplete read reuses its original `Start`. Resource and stream construction follows delivery admission and precedes terminal-observer arming, with no await between construction and arming. Get-data retains the live authorization permit in its incoming-value entry. Listing records the complete names vector before exposing a finite snapshot stream; consuming or dropping that stream does not query storage. This read policy does not apply to mutations.

`create-container` is an async accessor import with retained completion. It captures the import's invocation identity, attribution and tail activity before spawning a Store-owned continuation. That continuation owns authorization, Start admission, creation, timestamp readback, contextual retries and End. Dropping the guest future does not cancel it. An abandoned success drops its delivery token and records discard; an abandoned error still traps the Store task. The original import admits delivery before constructing the resource and arming observation. Physical Store loss can destroy the continuation; the service-owned entered mutation still settles its accounting, and reconstruction repairs the incomplete WriteRemote call under its original Start. Completed replay does not create again.

`delete-container` follows the same retained-continuation policy. It captures resource limits and checks the container Delete permission before entering storage. The continuation owns deletion, contextual retries, the successful live deleted-object metric and End even when the guest stops waiting. Completed replay neither deletes nor charges the metric again. An incomplete WriteRemote repair can repeat deletion under the original Start; deleting an already absent container succeeds without another accounting refund. Its unit result needs terminal admission but no resource construction.

`copy-object` and `move-object` also retain authorization, Start, provider work, contextual retries and End after the guest stops waiting. Copy requires source Read and destination Write; move also requires source Delete. Both keep the four original source/destination strings and admit the unit result on the original accessor. Completed replay makes no provider attempt. Incomplete WriteRemote repair can repeat the effect: when an earlier move removed the source, repair returns the existing missing-source error, even if the destination holds the moved bytes. It does not infer success from destination contents. Service-owned mutation accounting remains unchanged.

`container.write-data` snapshots the outgoing value's already-consumed bytes once, before its first await. The same owned bytes determine the request length, denied-call length, provider retry input and successful write metrics. This is not a stream drain: callers must finish transferring the body before invoking write-data. Authorization, Start, provider work, contextual retries and End use a retained continuation, independent of the borrowed outgoing resource after entry. Later stream writes cannot change that snapshot. Completed replay repeats neither storage nor metrics. Incomplete WriteRemote repair rebuilds bytes through guest replay; Start records their length, not their contents.

`container.delete-object` retains authorization, Start, provider work, contextual retries and End after guest cancellation. The continuation owns the container and object names, not the borrowed resource. Deleting a missing object still succeeds; completed replay repeats neither deletion nor metrics. Replay-resolution errors and errors while completing an allowed call keep their existing guest-error conversion. Authorization, Start, unknown provider outcomes, retry/backoff and final delivery failures still propagate as host errors. A softened failure has no fabricated End or delivery marker.

Live blobstore reads in `durable_host/blobstore/{mod,container}.rs` select the composed
`create_interrupt_signal()`. Provider completion has priority when both read branches are ready.
A read interruption abandons only the incomplete durable call and propagates the typed trap.
An entered DefaultBlobStoreService mutation transfers its original environment lock, storage Arc,
quota entry and owned inputs to a service-owned operation. Caller Drop detaches its await rather
than cancelling storage or settlement. The original accounting code settles the known result before
releasing the original lock. Success keeps its measured stock; a returned failure uses the existing
reservation refund. Drop never assumes that a remote effect did not happen. All mutation methods
use this ownership. A cooperative primary host call still awaits the result, retains creation's
required timestamp lookup and performs mandatory End before observing the stop. An entity runner
can cancel its whole body through `await_component_entity_body`; that Start may stay incomplete,
but service work still owns its quota settlement. The service task has no Worker/Store/oplog and
writes no late End. No second lifecycle or reconstruction path is added.

If the operation is lost without a result, the environment owner retains its
actual guard and typed TaskLost failure. Queued mutators are notified; queued and later
calls fail Unavailable before entering storage or quota admission. The host traps this infrastructure
failure before retry/result serialization or End. No credit or unlock is fabricated.
Detached task loss remains observable through mutation_failure. Production uses panic=abort:
a panic terminates the process, with no in-process recovery guarantee.
Healthy inactive owners can be pruned; failed owners keep the explicit obligation. Unknown work
requires operator reconciliation/service replacement. This local guard is not process-loss or
distributed exactly-once protection, and it does not repair partial-backend-error accounting.
A genuinely pending backend stays pending and can delay primary unload indefinitely.

Retry-delay interruption remains unchanged and can leave Start incomplete. Metrics, resource
registration and accessor delivery stay outside the read select. Buffered values and materialized
object names add no backend wait.

P2/P3 filesystem descriptor calls select guest observation of each admitted operation. Open selects
its attributes and open calls separately. Stat interruption escapes as a typed trap before error
serialization; completed stat history and replay timestamp restoration remain authoritative. A P2
file stream read, skip, write or write-zeroes runs in its own host call, at the next ordering point
of the stream's open call (`FileInputStream`, `FileOutputStream` in `wasi_filesystem/p2/types.rs`),
and observes the same signal; file stream pollables are ready at once and do no effect. A splice
with a file stream on either side runs as the durable host calls of its parts. Live multi-poll retains its existing Worker subscriber. Unknown stream pairs keep their paths.

A file stream, P2 or P3, holds no generation handle and no lease between its operations: each
operation takes the Store's current filesystem generation handle (`FileStreamOperation` in P2,
`filesystem_generation` in P3) and leases only while its effect runs. So a stream that replay
opened keeps working after replay hands its invocation over to the invocation loop, which
replaces the Store's reconstruction handle with the resident one, and an open stream does not
delay the hand-over.

A P3 file stream runs in a task of the Store (`FilesystemReadTask`, `FilesystemWriteTask` in
`wasi_filesystem/p3/{read,write}`): each read or write of a chunk is an effect at the next ordering
point of the open call's `Start` (`StreamOrder`), and the read chunk or write acknowledgement
reaches the guest at the ordering point after it (`FilesystemOrder::delivery`). The first chunk of a
read is the open call's own effect and reaches the guest with the call's return; the stream's
result resolves in the release of its end, or in a release of its own when the guest ends or drops
the stream first. P3 file prefetch, subsequent reads and result-future observation use the composed
signal. An interrupted read traps instead of reporting EOF. Write chunk effects and task completion
are not selected. `FilesystemCall` Drop keeps already-started work and its generation lease under the
filesystem module until completion. Guest observation can therefore stop while flush or write still
runs; unload must drain that work before deletion and actual permit release. Known-local synchronous
syscalls cannot be preempted inside a future poll, and started blocking tasks may delay drain. Cleanup
failures and unknown writers remain observable, not successful release.

`tests/api/interruption/host/blob_filesystem.rs` verifies monthly memory in both agent modes through
a real blob provider read. Its container-exists dependency stays Pending through physical release.
Durable cases retain and complete the original Start under the same invocation key after capacity
returns; ephemeral cases persist the typed monthly failure. The keyed pre-poll filesystem gate and
its synthetic stat cells are removed. They never established Pending of the metadata operation.
The lifecycle test
`interrupted_guest_observation_retains_started_call_and_drain` holds a started scripted flush and
proves deletion waits after typed observation interruption. These are separate observation and
physical-drain witnesses, not a native-XFS stall or universal release bound. Keep that evidence split
instead of building a new filesystem backend or suspension point to recreate the discarded claim.

`services/blob_store.rs` tests explicitly poll the actual provider-await helper and
DefaultBlobStoreService into backend Pending after positive stock reservation. They deliver the
typed stop with the backend still withheld, then check the environment lock, exact successful stock
and returned-failure refunds. This excludes a provider-ready/stop tie. The primary host cases in
`tests/api/interruption/host/blob_mutations/` separately require mandatory write/copy End, joined
physical cleanup and same-key reconstruction without another backend effect. They release the
backend after stop acceptance; the service tests establish the precise cancellation window.

Caller-loss tests compose the actual EntitySlot fence and component cancellation helper with the
real service/backend. They require reservation and lock ownership through cancellation, exact known
success/failure settlement and stored bytes. Panic/task-loss tests require retained guard identity,
no refund and typed rejection of queued/later mutators. Full-host unavailable cases separately require
an incomplete host Start, outer invocation failure and no fabricated backend End or guest Result Err.
Primitive composition is not a complete Wasmtime-entity/owner-oplog cancellation witness.

`tests/tool_streaming/durable_entity_blob.rs` supplies that separate witness through the actual
`ComponentEntityRunner`. It cancels the owner while a reserved write is pending, joins physical
entity/owner cleanup, and requires the original provider, environment lock and quota to survive.
Late service settlement writes no owner-oplog terminal. Ordinary same-key repair can put the same
object/content again without charging its stock twice; completed cold replay performs no new put.
The completion-first control retains normal End records, with no delivery/discard markers for the
host-internal entity root or serialized blob write. Exact raw records,
hydrated payloads and public projection checks are described in
[entity blob mutation after caller loss](reference/testing-patterns.md#entity-blob-mutation-after-caller-loss).
This does not resolve unknown process-loss or partial-backend outcomes into external exactly-once effects.

### Non-network frontend stream observation

P3 captured stdout/stderr chunks and result futures in `durable_host/p3/cli.rs` observe the
composed signal only while awaiting an acknowledgement or task result. A ready acknowledgement
or result wins first. The emitting task still owns log emission, acknowledgements and completion;
consumer Drop still queues its buffered remainder. Standard input remains disabled.

`stream_transport.rs` live input demand selects source receive against the same composed signal.
Interruption traps with `InterruptKind`, not EOF or a stream terminal. Schema wrap/unwrap and the
native-tool byte frontend pass the signal from their owning context. Pending item publication can
stop guest observation, but the consumer keeps its already-consumed publication future for existing
Drop completion. Terminal publication remains mandatory. A saturated primary queue can therefore
keep retained publication pending after the guest stops. Projection keeps its existing relay
lifecycle and Store-closure ownership; a typed durable-source interruption aborts the relay without
publishing an error terminal.

Durable schema and native-tool stdin share `DurableInputProducer::poll_value`. Receive admission
captures the composed signal after replay admission. Only the first live `reader.next()` selects
it. Once a source event wins, packed-batch collection, consumer-journal commit and nested mapping
work finish before delivery. Recorded consumer ordinals and offsets remain authoritative; local
`DurableInputError` keeps interruption separate from `SessionError`. Drop cancellation and
attachment fencing retain their existing owners.

Module tests observe actual quiet receive, bounded publication and CLI acknowledgement/result
Pending. They verify typed interruption, retained consumed output and final buffering, ready-first
behavior, nonidentity projection, and source-selected journal completion through a later stop.
Durable journal reload continues under the same session key without an invented terminal.
The keyed durable-source test observer and registry are removed. Actual receive-body tests own the
first-Pending, ordinal and Drop checks. The native frontend case retains the accepted session,
exact monthly cause, physical release, unchanged prefix and ordinary same-key continuation.
For these separate claims and the test-only result-wait startup boundary, read
[durable-source read proofs](reference/testing-patterns.md#durable-source-reads-without-a-runtime-observer).

P2 TCP stream I/O is recorded in `durable_host/io/tcp_streams.rs`; `durable_host/io/streams.rs`
routes a stream there when `finish-connect` or `accept` registered its rep. Each operation is one
durable call with no request payload:

| Operation | Function | Type | Recorded |
| -- | -- | -- | -- |
| `read`, `blocking-read` | `sockets::tcp::input_stream::{read, blocking_read}` | `ReadRemote` | the bytes |
| `skip`, `blocking-skip` | `sockets::tcp::input_stream::{skip, blocking_skip}` | `ReadRemote` | the count |
| `check-write` | `sockets::tcp::output_stream::check_write` | `ReadLocal` | the permit |
| `write`, `write-zeroes`, `blocking-write-and-flush`, `blocking-write-zeroes-and-flush` | `sockets::tcp::output_stream::*` | `WriteRemote` | the count, never the bytes |
| `flush`, `blocking-flush` | `sockets::tcp::output_stream::{flush, blocking_flush}` | `WriteRemote` | the result |

An error is recorded as `SerializableTcpStreamError` with its message and either the errno of an
`std::io::Error` or a socket error code: that of an I/O error without an errno, the P2 `ErrorCode`
that the native P2 TCP output stream of the Wasmtime fork fails with, or the
`wasmtime_wasi::sockets::ErrorCode` that its input stream fails with. Replay and live calls return
the recorded form, rebuilt as an `std::io::Error` of the matching kind, so the guest gets the same
error, message and `network-error-code` (for example `connection-reset` after a real peer reset)
live and on replay. Codes with no `std::io::ErrorKind` that Wasmtime maps back
(`remote-unreachable`, `new-socket-limit`, `concurrency-conflict`, `datagram-too-large`) are rebuilt
as a raw OS error with the errno that Wasmtime maps to that code. A trap is not recorded. A `write`
or `write-zeroes` beyond the permit traps with `not permitted to write`; that trap is a permanent
error, so the invocation fails without a retry that would reach the lost stand-in. A splice with a TCP stream on either side is made of the calls of its parts: the permit of
the destination (`check_write`, or `write_ready` for `blocking-splice`), the read of at most that
many bytes, and the write of what was read. `blocking-splice` writes with `blocking_write_and_flush`
like Wasmtime, so its bytes are sent when it returns; `splice` writes with `write`. A non-TCP side
goes through the durable host as a direct call on that stream would, so a TCP-to-file splice replays
its file write from the recorded bytes.
`blocking-write-and-flush` waits for write permits (the native stream's own implementation) and
traps above 4096 bytes before its `Start`, like Wasmtime.

Replay returns the recorded result and touches no stream. Every connection of a replayed stream is
lost, so its stream is a `LostTcpInputStream` or `LostTcpOutputStream`. An incomplete call runs its
operation again only on such a stand-in, which fails with `connection-reset` and sends nothing; a
native stream completes an incomplete call with `connection-reset` without any I/O. The first live
operation on a stand-in fails with `connection-reset`; the client sees the loss and reconnects.

Blocking calls keep `NativeIoWait` with the composed interruption sources around only the native
future. An interrupt leaves the `Start` incomplete (`abandon_for_trap`), and replay completes it
with the lost connection. Native stream cancellation, resource deletion and invocation-result commit
remain outside the select. Native-wait tests use real WASI pollables and streams with independently
assembled production sources; they cover deadline/entity cancellation before subscription and
during actual Pending, typed errors, native completion, and resource ownership.

`tests/api/interruption/host/p2/tcp/` exercise read, skip, same-socket, cross-socket and TCP-to-file
splice, single and multi input polls, with memory, prepaid compute and matching managed-XFS storage
in both modes through controlled TCP peers. The peer stays silent through monthly stop, physical
unload and permit release, and the input `Start` stays incomplete. Durable resume replays the
connect without connecting, completes the pending input (or repairs the pending poll, whose lost
inputs are ready at once) with `connection-reset`, and the `host-api-tests` fixture reconnects; its
result reports the number of lost connections. The completion tests let the input finish, hold the
selected terminal append through a monthly stop, then reconstruct completed history from the oplog
with the historical peer silent and no connection. `tests/socket_replay.rs` checks that sent bytes
reach the peer once across a restart with no bytes in the oplog, that a completed read replays with
the peer gone, and that a write error replays with the same error and no second copy.

The colocated native-wait tests of a TCP/TCP splice call the actual
WASI `HostOutputStream::blocking_splice` on separate input/output resources. Writable memory output
and quiet native input establish actual Pending without a Worker gate.
`native_splice_interrupts_actual_pending_without_output_effect` checks actual output capacity in
that test body, then requires no output effect after interruption. The tests publish lifecycle,
invocation/tail-work deadline or entity cancellation before construction or during that Pending,
require the typed trap and no output effect, then delete both real table resources. A completion-first
case transfers exactly one byte before a later stop. Raw selection remains unbiased; no ready/stop
tie priority is claimed. This is native source-to-wait evidence, not whole-Worker deadline/entity
coverage or real socket teardown. Peer-backed matrices check socket closure,
observable cleanup and same-key effects, not native Pending. Their immediate post-close flush is not an elapsed
billing interval; the deterministic closed-owner-window test above proves that separate guarantee.

These tests do **not** prove output back-pressure, post-consumption flush cancellation,
accepted/half-dropped socket combinations or external exactly-once: a write that was in flight at a
crash may have reached the peer, and the guest sees only the loss.

P3 HTTP monthly tests in `tests/api/interruption/host/p3/http/` withhold response headers or the
body suffix at the peer. Recovery retains the original send, consume-body parent and chunk Starts.
It verifies an already-delivered prefix before appending the suffix. There is no synthetic batched
scope or revert. The assertions require exact output, HTTP key, invocation count, terminals,
delivery markers and the full committed raw prefix. P2 HTTP producers and their dedicated tests
were removed with that unsupported API.

Raw P2/P3 TCP and UDP fixtures explicitly enable `agent_sockets.enabled` in their executor setup.
The production default remains disabled. Host HTTP, WebSocket and RDBMS clients do not depend on
that setting. A fixture without this opt-in can return access-denied before reaching the intended
native wait. Check the actual error rather than assuming the intended wait was reached.

P3 UDP `receive` in `durable_host/p3/sockets/udp/mod.rs` selects the same typed signal only
around the native live receive. Its durable call session leaves an interrupted
`P3SocketsTypesUdpSocketReceive` Start incomplete; its call-owned trap context preserves the
`InterruptKind` root cause. Replay resolution, End persistence, accessor delivery and native
bind/drop remain outside the select. The call remains `ReadRemote` and repairs its original Start.

UDP tests use fixture-controlled endpoints, results, oplog records and accounting.
A receive Start does not prove that a socket was created, bound or polled Pending.
Port reuse requires an independently known endpoint; UDP has no EOF. Completion-first
controls verify End and delivery, then preserve the selected invocation result through
commit and notification. These tests do not establish exactly-once datagram consumption
across the receive-before-End crash window.

P3 UDP keeps its endpoint in the socket's `SocketEntries` entry. Bind records the selected local
address (`P3SocketsBind`, also for port 0) and keeps the bind request in the entry; connect, send
and receive record every local-address change, such as an implicit bind or a wildcard bind that
connect narrows to an interface address, or a loss as `SerializableP3UdpEndpoint` in their
response. On Linux a connect that fails with `EINVAL` dissolves the old association before it tries
again, so the connect response also records when a failed connect left the socket disconnected, and
the entry then loses its remote address. Replay updates the entry and touches no native socket; the
address getters are not recorded and use only the entry. `disconnect` (`WriteLocal`,
`P3SocketsUdpDisconnect`) resets the local address to the bind request, or to the unspecified
address with port 0 after an implicit bind, because the native socket releases an implicitly bound
port, and records the native local address when it differs: the endpoint rebuild binds a fixed port
that Linux then keeps on the disconnect. Recording it at the disconnect, not at the call that
rebuilt the endpoint, keeps it when the guest dropped that call. At the first live operation,
`ensure_native_endpoint` binds the native socket on the address that
`SocketEntry::udp_rebuild_bind_address` selects and connects it again when the entry is connected,
without sending a packet. A local address that names an interface, such as the one a connect
selected, is bound as it is; an unspecified one is bound on the bind request's address with the
recorded port. A local address with port 0, which only a disconnect leaves, is restored by
`UdpSocket::restore_released_bind`: it binds the new native socket on that address and dissolves
the association at once, so the socket keeps the IP address without a port, as the disconnect left
the old one. A connect then keeps the same source address, receive waits and the next send selects
a port. The socket address policy
allows a fixed port only on a loopback address, so an unconnected wildcard or implicit endpoint
with a fixed port cannot be rebuilt and is lost. When the rebuild fails, the entry becomes `Lost`
and every later operation returns `connection-broken`; the rebuild is not checked against grants
again, each datagram still is. Send records only the target and the result, never the datagram. An
incomplete send completes with `connection-broken` and is not sent again; an incomplete receive
re-executes after the rebuild.

P2 UDP (`durable_host/sockets/udp.rs`) uses the same entry and the same lazy rebuild.
`start-bind` (`WriteLocal`) records the selected local address, `stream` (`WriteRemote`) the
result, `receive` (`ReadRemote`) the datagrams and their sources, `check-send` (`ReadLocal`) the
permit, and `send` (`WriteRemote`) the destinations, the result and the count, never the bytes.
The local address follows the P3 rules through the shared `SocketEntry` helpers: the entry keeps
the bind request, `stream(none)` on a connected socket resets the local address to it as P3
`disconnect` does, and `stream`, `send`, `receive` and `check-send` record every other change of
the native local address (`udp_local_address_change`), such as the port that a rebuild on port 0
selects. Its disconnect is a live `stream(none)` that records the native local address it leaves, as
P3 `disconnect` does, so a rebuilt fixed port is recorded where it stays. A failed `stream` records `disconnected`, as P3 connect does, when
it left the socket disconnected (Linux dissolves the old association on `EINVAL` before it tries
again); the entry then loses its remote address, live and on replay.
The guest's datagram streams are `DurableIncomingDatagramStream` and
`DurableOutgoingDatagramStream`; a replayed `stream` pushes them without native streams, in the
native order, so later resource reps do not change. At the first live operation the host binds the
native socket on the bind request's address with the recorded port (`udp_rebuild_bind_address`,
as P3) and calls native `stream` again with the recorded remote
address when the guest holds streams. A loss is recorded as `lost: true` and reported as
`connection-reset`, the code P2 TCP also uses for a lost connection (P2 has no
`connection-broken`). An incomplete send completes with `connection-reset` and is never sent
again.

WebSocket initial `connect` in `durable_host/websocket/client.rs` opens its `WriteRemote`
Start before acquiring the executor-wide connection-pool permit. The live pool acquisition
selects the existing typed interrupt signal without a Store lock. An interrupted acquisition
abandons the call for a trap, leaving its Start incomplete; it does not append `Cancelled`.
Only successful acquisition transfers the permit to the live socket. The subsequent handshake
has its own interrupt select; neither call completion nor resource-table registration is raced
with this pool wait. `tests/api/interruption/host/websocket/pool.rs` holds the sole pool slot with a
completed, loaded-idle Worker whose monthly permit and monitor have been released. A second
Worker parks on initial connect with no peer connection or receive Start. Six resource/mode
cases stop and physically unload that target before evicting the holder. Durable reconstruction
repairs the original connect Start and invocation key after the slot is freed; ephemeral failure
remains terminal. Peer handshakes and frames are counted as attempts, not external exactly-once
effects.

The initial `connect_async` handshake begins after a free pool permit is acquired.
`tests/api/interruption/host/websocket/handshake.rs` uses an in-process TCP peer
that reads the Upgrade request and holds back the response. Resource/mode cases stop the Worker,
close the half-open socket and return both permits while 101 remains withheld. Durable replay
repairs the original Connect Start with a new handshake; ephemeral failure is typed and a fresh
Worker probes the released pool. A completion-first control lets 101 arrive before exhaustion.
The handshake already selected the typed signal; these tests did not expose a production RED.

Completed durable Connect replay instead restores a `Replay` connection handle without a TCP
connection. A fresh Receive or Close opens its own Start, then acquires a pool slot before
reconnecting through the shared accessor helper. Store access ends before reconnect coordination,
permit acquisition and handshake waits. `tests/api/interruption/host/websocket/reconnect_pool.rs`
holds the only slot with another loaded-idle Worker. This establishes pool contention,
not an observed Pending poll. Both operations select the composed typed signal. The holder stays loaded until the
stopped target physically unloads. After holder eviction and capacity grant, each original Start
gains End then CompletionDelivered, with one new handshake and no historical replay traffic. `tests/api/interruption/host/websocket/reconnect_handshake.rs` instead starts with the pool free
and withholds the third TCP Upgrade response after receiving the reconnect request.
The typed stop closes that socket and frees the slot before the peer supplies
101; recovery repairs the same operation Start on a fourth TCP connection. Receive and Close
have durable memory, prepaid compute and managed-XFS durable-storage cases and completion-first
controls for each wait. Both post-permit handshakes use the composed interrupt signal.
Completed-connect replay is not available to ephemeral agents, which cannot resume or invoke a
reconstructed incarnation. Entity-local cancellation, a native ready/stop tie, timed receive,
reader/writer locks and send/close transport back-pressure remain unproved by these matrices.

A timed WebSocket receive is another distinct frame read: `live.reader.lock().await` completes
before `reader.next()` is wrapped by the timeout and raced against the composed typed signal.
`tests/api/interruption/host/websocket/timed_receive.rs` withholds the peer frame after a
valid Upgrade and checks the timed Receive Start and invocation result. This does not
identify an exact frame-future poll. The guest's deadline remains an ordinary guest timer. The
resource/mode cases check stop and physical socket/Store/permit/window release with the frame
still withheld, durable same-key repair of the original timed Start and ephemeral typed failure
with a fresh Worker probe. A separate one-second timeout-first control returns `None` before
any monthly exhaustion, then preserves its cached result. The existing frame select already
interrupted; no production RED or timeout/stop tie is claimed. The reader mutex acquisition
**precedes** that select, so these tests do not cover lock contention. Storage cases run against
real allocation measurement in the privileged managed-XFS suite.

A second timed receive on the **same** guest WebSocket can reach the reader mutex while an
untimed receive holds it in its native frame read. `tests/api/interruption/host/websocket/reader_lock.rs`
uses a promise created by that same guest invocation before either receive. The timed branch
awaits it before entering receive-with-timeout. The test verifies the committed create
response and completes that promise through the normal API. No Worker ordering gate or
observer remains. Guest import, promise completion or Start order does not establish
lock ownership or a Pending lock poll. Resource/mode cases
exercise **stop-only** physical cleanup with both frames withheld. The first
interruptible read releases its guard on an owner monthly stop, so the missing select around
the second lock await has no demonstrated normal-Worker RED. The timed deadline begins
after lock acquisition in the implementation; native tests no longer observe that private
ordering. An earlier durable two-read continuation failed
because replay accessors independently reconnected one saved handle through a one-slot pool.
The per-handle reconnect gate now serializes reconstruction: queued accessors recheck Live or
Terminal and do not acquire a second permit. Ordinary interruption/reconstruction tests in
`tests/websocket.rs` cover this fix. The monthly reader-lock cases remain stop-only and do not
prove same-key two-read continuation after monthly suspension. Entity-local cancellation and
the writer mutex are distinct.

### Resident lifecycle unit and identities

The primary Store and every current entity Store are one resident lifecycle unit. The ordinary
establishment task begins the matching owner's entity fence, signals the primary Store and drains
fenced entity bodies. Invocation-loop teardown uses the same entity owner before physical unload.
Startup waits for the current establishment tail and checks the idle request state before reopening
entity admission. The wallet installer owns the one tool/replay-generation reset. Restart and suspend
discard resident Stores; reconstruction recreates entities from the owner's oplog rather than carrying
their resident state forward. No generic stop-progress registry or frozen-cause election remains.

Three identities at this boundary are deliberately different:

- `AgentFingerprint` is the persistent `Create` identity and namespaces durable derived state.
- The cached `Arc<Worker>` identifies the concrete owner shell in `ActiveAgents`; stale shell A
  can remove or fence only itself, never replacement B cached under the same `AgentId`.
- `ActiveAgent::entity_fence_generation` identifies a resident entity-admission epoch within that
  shell. Reopening admission succeeds only for the generation that was fenced.

An oplog shutdown handle is a fourth, narrower capability: it targets the captured open-oplog
generation. It is not a worker identity or entity-fence generation, and ordinary worker retirement
may reuse the same open oplog. Executor shutdown fences every registered oplog generation before
cancelling executor-owned task execution, abandons transient entity work without semantic
finalization, joins Store destruction and retained callbacks, then joins those captured oplog
layers. These distinctions prevent an old owner from removing, reopening, or writing lifecycle
state for its replacement without adding a second recovery path.

The production shutdown token closes transaction admission, fences oplogs and cancels worker
tasks through the `InvocationLoops` watcher before gRPC stops. `server.rs` waits for tracked
shutdown work within `SHUTDOWN_GRACE`, then stops the server join set. This interval can therefore
refuse requests even though the transport remains open. `wait_for_exit()` also stops worker roots
and joins cleanup; it is an active drain, not a passive wait. Worker construction and memory-eviction
transactions admitted before shutdown finish before worker metadata and captured oplog layers close.
An explicit drain also closes transaction admission without relying on external token cancellation.
Concurrent drain callers serialize, and a failed drain keeps registrations for retry.

On executor shutdown, the active-agent cache task removes its cached workers regardless of TTL.
Each worker owns the service graph that owns the cache, so leaving the entries cached would
retain the graph and its storage pools after task cancellation. This drops cache references only;
it does not record an interruption or delete persisted agents. In-process replacement still waits
for the previous executor's invocation loops and oplog generations to drain.

Explicit interruption retires the cached owner and fences its replacement startup. Automatic
shard-assignment recovery leaves `Interrupted` workers stopped, even with queued invocations or
updates; an executor restart or shard move is not a request to resume them. If the worker
has already unloaded (for example during OOM backoff), the retiring owner must commit an unclaimed
terminal interrupt and notify invocation waiters before removal; no Store remains to do it. A
terminal interrupt already claimed by the invocation loop is not recorded again, and a completed
or failed invocation is not overwritten. A claim retains its exact request, so teardown cannot
requeue that same cause. The ordinary callback owns an automatic terminal, even when a later stop
signals while its append is pending. No driver captures, joins or claims a private result writer.
FIFO-folded status prevents invocation exit from recording that outcome a second time. Permit-wait
and pre-owner-generation stops retain ordinary startup finalization and acknowledgement; they
cannot reuse a previous owner's marker just because the shared counter is unchanged.
A distinct terminal following a completed Restart keeps its own queue
demand while the original publication stays Restart. Normal loop stop or joined owner retirement
commits the unclaimed status marker once, including an outer-loop concurrent-permit wait with no
new Store or permit. An unloaded Suspend or Interrupt writes its ordinary lifecycle hint without
deduplicating against an earlier Suspend. A later pre-owner attempt also writes its own hint even
if the resident counter is unchanged. These hints do not replace committed invocation results or
rewrite the earlier prefix. See [the Suspend timeline](reference/timelines.md#10a-unloaded-stops-write-ordinary-lifecycle-hints).
Loop stop never claims a terminal merely to discard it. Tests:
`tests/scalability.rs::interrupt_during_oom_backoff_is_durable_before_restart` and
`tests/resource_limits/mod.rs::concurrent_agent_limit_restarted_waiter_stops_without_permit`.

A simulated crash (the `SimulateCrash` request) selects `Restart` for Running, Suspended and
Retrying workers. It never turns a simulated crash of a parked worker into a permanent
interruption. If no invocation loop remains, the existing promise, scheduler or permit wakeup
starts reconstruction; the queued restart does not fail the invocation waiter or append
`Interrupted`.

When a trap chooses `RetryDecision::Delayed`, the invocation loop snapshots the finite command
prefix already queued before teardown. Duplicate `WorkAvailable` edges in that prefix collapse to
one resident-work hint; commands arriving after the snapshot remain queued and can shorten the
delay. This preserves lifecycle-control semantics without treating every edge notification as
independent work. Replay always runs to the oplog tail during instance preparation; there is no
paused replay and no command that resumes one.

Environment and application deletion invalidate component metadata, environment state and agent
type caches before awaiting owner retirement. New metadata lookups then observe deletion instead
of admitting requests against a retiring cached owner.

External metadata observation uses a fallible FIFO status read that repairs a detached projection
before returning it. Unreadable history returns its cause rather than a stale status; once history
reads again, the next observation reconstructs the status without starting the worker. Cleanup
keeps its non-repairing FIFO read so an unreadable oplog cannot prevent runtime teardown. If the
actor has stopped, the lookup takes the cold oplog lifecycle guard, verifies retirement, joins
writer completion, and reconstructs from persisted metadata and the oplog. A failed deletion can
therefore leave a cached but stopped worker observable until removal is retried. Missing storage
means absence; failed reconstruction means an error, never a stale cached status or permission to
restart work.

Ephemeral response leases delay only normal archival, not Store unloading or explicit retirement.
The shared gRPC owner lookup acquires the lease before reading session metadata or accepting work.
If normal archival already fenced the owner, lookup joins archival through cache removal, then
resolves an observation-only owner from storage. Archive failure or cancellation rejects the lookup;
it never grants access to the old poisoned producer or restarts the ephemeral invocation.

Owner retirement stops execution before retiring the stream producer, draining lifecycle and
forwarding work, committing and stopping status writers. Ordinary API Interrupt acknowledges
stopped execution and terminal establishment without waiting for transport capacity. Its existing
owned retirement task keeps the cached generation and producer until admitted attachment
projections finish pagination, nested mapping journals and detach. Queued-to-ready transitions
transfer the projection lease; generic execution sessions and outward response consumption do not
hold it. The task releases the owner-cleanup lock while waiting and rechecks ownership and deletion
after reacquiring it. New projection admission closes at retirement. Normal ephemeral archival
waits for both response and projection leases. Environment unload, lost shard, shutdown and actual
producer poisoning can end projection waiting; destructive escalation latches before joining
cleanup. A lost shard fences immediately and writes no terminal. Normal retirement never leaves an
old writable projection behind after removing its cached generation.
An interrupt queued while the Store is suspended reaches no guest; the invocation publishes it when
it sets the Store running (`publish_interrupt_queued_before_running`), so a guest that blocks on a
stream read still observes it. Only explicit interruption records a pending terminal interrupt.
Archival moves the oplog before removing the cached worker. The open oplog generation and its
forwarding wrapper may be reused by the next worker, so ordinary retirement does not close their
task admission or forwarding. Deletion claims ownership under the same owner-cleanup lock, then
drains the resident stream producer before running maintenance on a private producer. Failed
maintenance is drained before a retry; only deletion closes the oplog generation permanently.
Archive transfers append and verify the destination before dropping the source. Archive storage
failures therefore fail only that maintenance attempt: they are logged, never fail the agent,
the authoritative source remains intact, and threshold, scheduled or sweep maintenance retries
with per-agent backoff. A scheduled retry remains valid when later commits advance the oplog tip.
An oplog read that does not give the requested entries (an archive chunk that does not decode, a
blob or indexed storage failure of an archive level, a gap) is never treated as absent data. It
returns `UnreadableOplog` (`services/oplog/reader.rs`: the agent id and the `OplogReadError` with
its source, such as `archive layer 1`), and the read paths of replay, status folding and recovery
carry it up. The read error is classified: a storage that did not answer after its retries
(`OplogReadError::SourceUnavailable`, from `OplogArchiveError::Unavailable`: an indexed storage
`Transient` or `Indeterminate` error, or a blob error that `BlobFailure` calls transient or
refused) becomes `RecoveryRequired`, which the start and the invocation retry with backoff and
shard-assignment recovery retries by failing the assignment. Corrupt data, a gap, an invalid range
or any other storage error becomes `WorkerExecutorError::OplogFailed`. Every rule below that names
`OplogFailed` is about that terminal kind; the same read through storage that did not answer
gives `RecoveryRequired` instead. `OplogFailed` fails that agent only, fail-stop: the start ends
through `StartProblem::OplogFailed`, which passes the error in every column of the
outcome table (no skipped or rejected record, no failed update), and the recovery path records it
as a terminal `Error` entry, so the agent is `Failed` with the cause. Shard-assignment recovery
(`get_running_workers_in_shards`, `recovered_status`, `recovered_restart`) logs and skips an agent
whose oplog failed instead of failing the assignment, so the other agents recover. Nothing deletes
or rewrites the unreadable data. The `try_*` reads of `Oplog` and `OplogService` stay the
maintenance reads: they return every storage failure as text for the transfer and the sweep to
retry.

The retained start of an agent oplog is the first index that the oplog keeps
(`services/oplog/retention/`). It is a key-value record in the persistent namespace
`AgentOplogRetention`, with one field for each agent mode and incarnation fingerprint, while the
agent has oplog rows; a release of the rows moves it into the bottom blob archive (see *Release of
a fully archived oplog*). An absent record in both places means index 1. Oplog
indexes never renumber, and the start only moves forward. `advance_oplog_retention` folds the raw
revision changes strictly before the new start. It writes the start and revision together with a
compare-and-set. If another advance wins, it reads the new boundary and folds again. Before binding or reserving an awaited RPC, its status actor pins an `INITIAL` protocol floor in that same CAS record. If expiry won first, participation fails; if the pin won, expiry cannot remove cold-rebuild dependencies. The pin lasts until incarnation deletion, including after acknowledgement or source revert. This conservative floor does not prevent archive relocation: the archive and primary oplog remain one history. Cleanup removes only the deleted incarnation's field. Only tests advance the retained start, so in production every oplog starts at
index 1. `RetentionOplogService` sits directly on the base oplog service, below the plugin
forwarding layer, and it is the only layer that reads the record. A staged oplog
(`create_staged`) is the handle of the inner service. `create` and `create_fresh` read no record,
so a new oplog starts at index 1; a later `open` reads the record. `Oplog::retention` and
`OplogService::retention` give the plain `OplogRetention` value. Its pure rules give the reads:
a walk in chunks reads with `chunk`, and a public page reads with `page`; `range`, `clamp`,
`retains`, `create_read` and the agent checks give the rest. A walk with a fixed start, such as a
fold from a status baseline, a replay cursor walk, `max_issued_epoch` or the creation receipt of
a fork export, counts its reads itself and does not move its start. The lookup of the component
revision of a fresh public read (`scan_component_revision`) uses the revision before the retained
start, then folds the retained entries before the page's start. It charges each scanned batch to
its allowance. An update at the retained start still applies when the reader reads that entry.
The replay cursor reads each deleted region from the
retained start (`deleted_region_contains_start`), because a snapshot recovery skips the region
from index 2 to the snapshot. Some walks need the
whole history, because a walk from the start gives a wrong result: the full status rebuild, the
revert preflight, the epoch fence of a stream fork revert (`max_issued_epoch`) and the creation
receipt of a fork export. The full status rebuild, the revert preflight and `max_issued_epoch`
with no earlier fork cut read more than the `Create` entry from index 1, so they fail as expired at
any start above 1. Only the creation receipt reads the `Create` entry alone and then from index 2,
so it reads with no error at a start of 2. A read below the start returns
`OplogReadError::Expired { retained_start }`. The exceptions are an empty read and a read of the
`Create` entry alone at index 1, because that entry is the identity of the agent. A read of more
than the `Create` entry from index 1 is expired. This includes a page and a guest chunk, because a
page has no fixed end. `range` and `chunk` do not refuse such a start: they move it to the retained
start. When a public page has no `from` or cursor, the worker service asks the internal metadata
RPC for the retained start. It authorizes the page window before dispatch and passes that start
explicitly. A concurrent advance past the authorized start returns expiry. The service does not
retry at a new start. A new guest search starts at or after the retained start. The host parses the query
before resolving the start. If the start is after the authorized window, the batch moves the cursor
to the start without scanning candidates. The revision lookup can still read metadata such as
`Create`. The search leaves its cursor unchanged if the query is invalid, the read fails or the grant
denies the batch (`SearchOplogEntry::apply`),
so its next batch still starts at the retained start. The count-based revert walk
(`cut_point::cut_before_last_invocations`) takes the retention and ends at the retained start. The
single entry read of the public oplog serves the `Create` entry. A `Gap` that ends below
the start becomes the same error, and a gap that ends at or after the start stays a read error.
At full retention, `length` keeps the underlying count. After a cut it counts from the retained
start through the committed tail and still returns an error if a layer cannot count its storage.
The last index does not change. A range page checks its
`to` and its cursor against the start before it checks the range, so a range without `from` whose
`to` or cursor is below the start is expired. When the walk of the last error reaches the start
with no invocation boundary and no error while the agent is failed or retrying, the last error is
the expired error. The revert walk gives no cut when the last index is below the start. The stream readers keep
the expired error typed: the consumer probe and attachment check the record that introduced the
reader, the consumer journal scans the retained suffix, and the producer index uses
`unknown_local_stream` to distinguish an expired
local stream reference from corrupt history. A nested registration whose parent is below the
start gives `CorruptHistory`. A handle of a stream that the index does not know is expired when
the start is above 1, and a cursor below the start is expired. A producer request keeps only the
expired read error typed (`DurableStreamRemoteError::from_producer`). The expired error becomes
`WorkerExecutorError::OplogFailed` with the cause `OplogFailure::Expired`. It crosses gRPC as
`OplogExpired` and REST as HTTP 400 `OPLOG_EXPIRED`, and the guest oplog API gives it as
`internal-error` whose text names the expired cause and the retained start
(`guest_oplog_read_error`). A status fold from a cached status that is two or more entries below the
retained start, so that its fold reads below it, is expired, and the status goes on to the clean
status checkpoint. An initialization whose result is below the
start is answered from the status while the status holds that result (its exact membership or its
recent results): a completed constructor result in `invocation_results` proves
that the agent was initialized, and the status names the key of the initialization of a fork. A recovery that has no usable restore source at or after the start fails with this
error and keeps the oplog. `delete` removes the record only after the delete of the oplog returns
`Ok` (fenced for a durable oplog), so a refused delete keeps the start.

Opening an oplog can fail (`OplogService::open`/`create`, `OplogConstructor::create_oplog`): an
archive level whose last index does not read, or whose owning-epoch record fails after its
retries, fails the open, and the open-oplog cache keeps nothing. The open fails with
`OplogFailed`, or with `RecoveryRequired` when the storage did not answer. A stream session index
rebuilt over an unreadable oplog returns `SessionError::Unreadable`, which keeps the
`UnreadableOplog` up to the boundary, where it becomes `OplogFailed` or `RecoveryRequired` by its
kind. An invocation session attachment records a failed session terminal (`fail_protocol`) only
for a violation of the session protocol (`grpc/invocation_session/mod.rs::end_attachment_on_failure`).
When a read of the session history meets storage that did not answer (including a stream payload
download), the attachment ends without a terminal frame, and the client reattaches from its
durable cursors. A fence or an oplog that failed for good goes out as its worker error and
records nothing. An ephemeral oplog whose writer task cannot store a batch in the first
archive layer latches `OplogError::ArchiveWrite` like the fence: every later add and commit is
refused, so the agent stops. Every caller that handles a fence handles both as `OplogRefusal`
(`services/oplog/mod.rs`): the status actor answers its receipts with the refusal, and a write
that cannot report it (`Worker::add_to_oplog_or_retire`, the log policy, the oplog processor
checkpoint) leaves it to the next write that can. Only the fence records a retirement: a failed
terminal entry of an interrupt that is not a fence fails the waiters with its cause, not as a lost
shard. A commit whose status the status task must rebuild from an oplog that does not read (when
the incremental fold of the commit fails) is refused with
`OplogRefusal::Unreadable`, so the start fails with `OplogFailed` (or `RecoveryRequired` when the
storage did not answer); unlike the fence and the archive
write, it is not latched on the oplog, and the caller that receives it fails the agent. The
status stays detached until a later fold or rebuild succeeds. A caller that took the early receipt
of `commit_oplog_before_status_update` does not wait for the refusal, so the owner finds it
itself: the invocation loop chooses work only from `Worker::get_repaired_status`, which rebuilds a
detached status first, and a rebuild that fails again is recorded like a failed recovery and
ends in infrastructure recovery or in a stop with `OplogFailed` (`unreadable_oplog_outcome`). A
pending invocation whose entry or payload does not hydrate takes the same path:
`hydrate_pending_invocation` classifies the failure as `RecoveryRequired` or `OplogFailed`, and the
loop does not retry it immediately.
Status rebuilds also classify retained `StreamSession` payload reads through
`OplogServiceOps::download_payload`: a backend failure gives `RecoveryRequired`, while
a missing reference or undecodable payload gives `OplogFailed` for that agent, with the entry
index and cause. Reverted payloads do not participate in the rebuild. Regions that invalidate
even the empty status baseline are corrupt history; they do not mean the worker is absent.
`AppendInvocationIfVersion` also rebuilds a detached status before it checks the key. A detached
status can still name an invocation whose completion was committed and published as current, so
the hydrated result cache keeps the keys of committed completions that the status has not folded
yet, apart from the evictable payloads, and the terminal stop (`fail_pending_invocations`) does not
fail those keys. For a key that it fails, it caches the typed agent error and stderr of an
`InvocationFailed` (any other error as `AgentError::Unknown`), so a later lookup of the key returns
the same error as its waiters. When
`on_invocation_failure` cannot record the failure of an invocation, the refusal takes the
classification of its agent error (`terminal_entry_refusal` in `durable_host/mod.rs`). An oplog
that failed for good fails the invocation with its cause. A storage that did not answer returns
`InvocationFailureDecision::RecoveryRequired`: the invocation stays pending, and the agent goes to
infrastructure recovery. When a latched archive write keeps the terminal entry of an ephemeral
invocation out of the oplog, the terminal stop gives the waiters `OplogFailed` instead of the
ordinary end of an ephemeral agent. Any other `OplogError` on those paths stays
fail-stop. Entries committed with `CommitLevel::Deferred` before the failure
were already acknowledged and are missing from the archived history; an ephemeral agent is never
resumed from that history, so the agent stops instead of the process. The storage failures of the
primary oplog are outside this rule and still stop the executor.
A write the shard-epoch fence refuses is not a storage failure: it ends the transfer as
`OplogError::Fenced`, latches the oplog's fence and is never retried, because the oplog now
belongs to the shard's new owner (see "Resharding, revocation and the oplog epoch fence").

Producer-targeted attachment controls (consumer-side finalization, activation, refresh) reach the
producer's executor through `Rpc::control_durable_stream_attachment`, which returns
`DurableStreamRemoteError` like slot reads. A producer that is recovering, fenced, or being deleted
answers `Unavailable`; the caller retries with backoff instead of failing. A producer that no longer
exists answers not-found, and consumer-side finalization treats that as success because the
producer's own deletion cascade already dropped the attachment. Consumer deletion bounds each
producer finalization with a timeout so a producer that never becomes reachable fails the deletion
attempt instead of hanging it; the attempt can be retried. Producer deletion never waits for
consumer cooperation.

Cold acquisition reserves one unresolved `Worker` in `ActiveAgents`. `initialize_with` owns one
shared attempt independently of request cancellation. `finish_construction` prepares resolved data
privately; failure drains and joins attempt-owned work before returning to `Unresolved`, without
deleting persisted data. Existing waiters receive that attempt's error; later explicit demand
retries by reloading persisted identity and pending initialization. Local success publishes the
resolved data and `Unloaded` state. Remote topology recovery and dependent finished-session recovery
run together in the post-publication reconciler, preserving the deletion gate: attachment RPCs can
acquire mutually referring cold workers on different executors, so awaiting them before publication
would create a cycle. Local readiness does not authorize a merely prepared stream attachment. The
reconciler folds only through the committed `last_known_status.oplog_idx`. Once its topology cache
has no unfinished recovery, it parks on committed stream-state notifications even while attachments
are active. First producer load wakes a worker with no prior stream history; committed terminals
wake deferred session completion after the status fold. Only failed or unfinished recovery arms a
retry deadline. Stale producer attachments are reconciled lazily, including before deletion decides
which dependencies remain. A source read repairs a missing producer activation only after checking
the exact committed Active consumer topology; healthy reads do not enter the mutation lane.
Each reconciler uses a child of the executor shutdown token, so graph shutdown stops new recovery
passes and wakes parked reconcilers. Explicit owner retirement, revert, and
deletion cancel and join the reconciler's in-flight pass; TTL cache retirement does not itself cancel
or join the reconciler.
Tests: `tests/worker_initialization.rs` exercises shared failure, real actor completion, cancellation,
existing-only acquisition, reciprocal cold topologies, and reconciler graph shutdown.

Create admission is caller-specific even when construction is shared. After construction completes, `worker/acquisition.rs::ensure_created` checks exclusive followers, warm acquisitions and cold reloads against the original Create under the oplog lifecycle guard. Only the initiating caller whose attempt actually wrote Create gets the new-creation exemption; starting reconstruction does not qualify. That caller completes even if its shard left after Create committed; retirement then gives up the published worker. A caller's rejection never replaces shared construction success. Nonexclusive demand joins after owner-kind validation without taking the lifecycle guard, so maintenance does not block warm invocation acquisition. Exclusive Create without a matching supplied key returns `AgentAlreadyExists` (HTTP 409), even with identical overrides. With the same key, compare request kind, canonical key, the full caller record, environment overrides by name and config overrides by path: equal identity retains the original fingerprint; changed identity returns `CreateIdempotencyKeyConflict` (HTTP 422). Normalize incoming config through each stored override's projected schema, not current deployment defaults. Tracing context is not retry identity. If deletion wins exclusive admission, return a retryable routing error rather than an unknown-agent result; the retry can create after deletion removes the cached generation. The worker-service generates one internal key per logical create outside its routing retry closure; transport and shard retries retain that key and fingerprint. This key is independent of the user's Idempotency-Key. The gRPC preflight is absent; constructor startup and waiting remain separate from admission. Tests: `pre_create_single_flight_admits_each_caller_against_the_winner`, `exclusive_retry_after_partial_construction_uses_the_persisted_identity`, and `create_config_admission.rs::identical_keyed_record_config_retry_is_admitted`.

RPC resolution is separate from reflection. The async `upsert` and `lookup-agent-id` imports in `durable_host/rpc/host.rs` record a compact `RpcAgentTypeReference` through `golem/agent.rs::lookup_agent_type_access` with `rpc_agent_type_response`, in a non-cancellable `ReadRemote` call, `golem::rpc::wasm-rpc::resolve-agent-type`, before constructor validation and the upsert connection or keyed existence Start. This call is the type-lookup prelude of those imports. It retains the type name, type ID and full implementer, including exact component revision and ownership fields; account metadata from a later fetch must not replace those recorded fields. Live execution and replay load that exact revision and find the schema by name, without rediscovering the current deployment or falling back to another revision. Create and get-by-ID retain their existing durable boundaries and record the reference inside their result; get-by-ID pins the existing agent's actual revision. Host validation and stream classification still use the full reconstructed schema. Explicit reflection retains full schema payloads. RPC reconstruction still depends on retaining the selected component metadata, as its stream classification already did.

Constructor validation is independent of keyed addressing. `ParsedAgentKey::canonical_constructor` validates typed parameters against the implementing schema without a length limit; only constructing an `AgentKey` enforces the 512-byte canonical key limit. Unkeyed and ephemeral targets serialize and decode the constructor directly, including remote dispatch. An ephemeral RPC proxy has a domain-separated logical identity derived from its constructor; that identity never addresses an instance. Each invocation still derives its actual target from its invocation owner key.

The constructor is an invocation. `InvocationId::constructor` derives UUIDv5 with the persisted `AgentFingerprint` as namespace and the exact UTF-8 bytes `constructor` as name. Creation, joining and reconstruction share that ID; deleting and recreating a keyed agent changes it. During private worker preparation, derive from the local metadata, not the unresolved `Worker`. The guest invocation context exposes the owner-qualified ID and preserves the recorded creator as caller. Initialization has no attached scope card. Snapshot save/load, component bootstrap and oplog processing still expose no invocation ID. Ordinary invocation get/list include constructors. A constructor can bind itself and schedule without awaiting the scheduled method; the serial loop runs the method after the constructor invocation settles, not merely after the constructor returns. Awaited self-calls remain rejected. Tests: `invocation_context`, `invocation_reads`, and `worker_initialization::constructor_self_schedule_survives_restart_but_self_call_is_rejected`.

After admission, executor create and REST create await `Worker::await_initialization`, not
`WorkerLoaded`. Subscribe before reading the authoritative constructor result index by its typed
`InvocationId`. A recorded success returns the original fingerprint without starting a Store. A terminal constructor
Invocation Error or Exited becomes `AgentCreationFailed` with the agent ID and cause. Pending
initialization uses ordinary startup, never another constructor reservation. An interrupted retry
remains interrupted. Startup, storage and routing errors keep their operational classification;
synthetic warm-cache failures cannot establish a recorded constructor failure. A later method
failure cannot replace constructor success. Forks resolve the retained source initialization key.
Preparation remains suspended and neither starts nor waits for initialization.

Constructor verification can use the exact terminal position of an unprojected committed completion,
even with payload caching disabled, or a successful hydrated completion. It validates the terminal
entry and initialization payload through the open oplog handle, which includes entries handed to
the asynchronous writer but not yet stored. It neither scans the oplog nor waits for an archive
write. Synthetic cached failures still require a recorded terminal from the result index.
Test: `oplog_unreadable::an_ephemeral_constructor_completes_while_its_archive_write_is_pending`
holds that write until Create returns.

The `Create` entry records the request that created the agent in `CreateParameters.create_request`,
and `AgentMetadata.create_request` carries it after every load. `CreateRequest` holds the kind
(`GetOrCreate`, `Exclusive`, `Unkeyed` or `Fork`), the creating request's idempotency key, its
caller and its invocation context. Callers pass a `CreateIntent`. An explicit create
(`CreateIntent::Create`) records its key. An invocation that creates its target
(`CreateIntent::Invocation`) records its idempotency key only when its owner has no key
(`Unkeyed`); a keyed target created this way records `GetOrCreate` and no idempotency key. An invocation session passes the owner key of its `request_key`, from which clients
derive an ephemeral target's ID. The recorded `wasm-rpc` activation call sends the key derived
from its own `Start`, so a repaired activation sends the same key. A re-activation of a recorded
target sends no create request: it builds a `ReplayedDemand` with the recorded fingerprint. A fork
target records `Fork`, no key and the forking agent as its caller. A self fork also records the forking
agent's current invocation context; a fork through the worker service records a fresh context.
When a reload finds only `Create`, `prepare_worker_data` enqueues `AgentInitialization` with the
recorded caller and context, not with the loading request's. The resident `unpublished_create`
flag only records that an attempt committed `Create` and the worker is not published yet; it
carries no caller or context. Tests:
`restart_initializes_a_partially_created_agent_as_its_recorded_creator` and
`grpc_create_records_its_kind_key_and_caller` in `tests/worker_initialization.rs`, and
`durable_rpc_activation_repeats_its_key_after_restart` in
`tests/rpc/held_response_restart.rs`.

`CreateParameters.never_live` is the never-live mark of a sandbox agent. Agent creation writes
`false`; only a fork sets it, from `ForkWorkerRequest.never_live` or from a marked source. The status fold copies it into `AgentStatusRecord.never_live`
and never changes it. `AgentStatusRecord::reported_status()` gives `Sandboxed` for a marked agent
and the folded `status` otherwise; the folded `status` never holds `Sandboxed`, and control code
decides by it, never by the reported status. Every outward view reads the reported status: the
filter's `status` leaf, gRPC and REST metadata (with the folded status in `underlying_status`), the
guest's metadata and enumeration (`AgentMetadataForGuests`), the running-agent fast path and the
status metrics. Tests: `the_never_live_mark_survives_folds_and_reports_sandboxed_over_the_folded_status`
in `worker/status/tests.rs` and `ordinary_agent_is_not_never_live_after_restart` in
`tests/observability.rs`.

A marked agent never runs guest code live and never reaches a peer. It starts only for a pending
update: `start_if_needed`, the recovery rules and generation admission at the top of the outer
loop refuse it otherwise, and `Worker::stop_marked_unless_update_pending` is the one locked
recheck-and-stop for it. An activated automatic update, also to its current revision, replays
the history and writes one `SuccessfulUpdate` or `FailedUpdate`; an exited agent refuses it, and
`disable_wakeup` only queues it. Ingress refuses new work and update dispatch refuses a manual
update with `AgentNeverLive`, because a manual update runs the save hook as a live invocation.
No management read starts it, also while an update is pending: a file read or a listing in
`NewestSnapshot` or `Latest` mode reads the filesystem snapshot that `filesystem_snapshot_of_start`
selects, as for a failed agent, or gives `FilesNotReconstructible` without one
(`grpc/filesystem.rs::without_start`), and `get_existing_running` refuses a wallet read and a
`Live` mode file read or listing with `AgentNeverLive` before `start_if_needed`.
Its replay cursor never publishes Live: settling
ends in `ReplayTransitionPhase::Ended`, which releases the replay events, and every consumer of
`FinishReplayToLive::Ended` stops with `InterruptKind::NeverLive`, which writes nothing. Ordinary
replay executes no new call: a call without a recorded result executes only in the snapshot load
hook of the update's baseline, and there it is admitted only if it is `ReadLocal` and not `Custom`
(`durable_host/never_live/mod.rs::admits`), at the five bootstrap-refusal sites, before
read-only strictness; a refused call traps with `NeverLiveEffectRefused`, which every classifier
keeps typed up to the outcome table, where it is `NotReplayable` / `UPDATE_NOT_REPLAYABLE`.
Native peer boundaries (P2 TCP connect, a native DNS lookup, a P3 HTTP send, an incomplete
transaction terminal, a quota throttle, whose `Resume` and suspension a recorded throttle
reaches on replay) are refused before the native call. Stream maintenance, the oplog processors and the constructor
re-enqueue do not run for a marked agent. Tests: `durable_host/never_live/mod.rs` and
`tests/never_live.rs`, the `*_load_hook*_replay*_on_a_never_live_fork` cases in
`tests/filesystem_snapshots.rs`, and the never-live cases in `tests/filesystem_snapshots/file_reads.rs`.

Lifecycle operations acquire the cached or persisted `Worker` through an existing-only path, so
interrupt, delete, resume, update, revert, plugin changes, file reads and listings, wallet
reads, cancel and connect never create an absent agent.
Management mutations carry the fingerprint of the metadata authorized by the worker service through every routing retry, even when the caller omitted `expectedFingerprint`. Delete compares it under the instance mutex before claiming deletion. Interrupt, resume, update, revert, plugin changes and public cancellation check the acquired worker under the same mutex, then operate only on that pinned worker. Fork carries the authorized source fingerprint into the source-oplog lifecycle guard. A retry cannot capture the fingerprint of a replacement at the same ID. Invocation-handle operations and promise completion retain their separate incarnation-bound authority.
`ActiveAgents::get_existing_with_fingerprint` is the one exact-incarnation guard: with an expected
`AgentFingerprint` it answers `AgentNotFound` for an absent agent and for another incarnation,
whether the worker was resident or loaded cold. A caller that joined another caller's load loads
again with its own fingerprint when that load answered not found. Invocation admission uses the
guard for every mode when `InvocationStart.expected_callee_fingerprint` is set, before any
schedule or `PendingAgentInvocation`, and validates a schedule against the pinned worker; such a
request cannot be `KnownFresh`. A generation under deletion stays cached until the deletion ends,
so with a fingerprint set `Worker::get_exact_existing_suspended_for_response` and a refused
task-scope bind answer with `Worker::pinned_deletion_refusal`: `AgentNotFound` once the deletion
has completed `DurableStateRemoved`, because nothing committed to the generation can run after
that, and the unpinned "Worker is being deleted" refusal before then, because the deletion can
still fail and leave an invocation an earlier attempt with the same key committed. A failed
deletion attempt and a lost-shard retirement keep their own errors. A failed deletion leaves its
stopped generation cached until a retried delete claims it, so the reads that can reach a resident
worker without a bound task scope use the fallible status reads. They include admission before the
bind, with or without a fingerprint; local RPC reads, including the pinned status and the wait for
an invocation result; the gRPC interrupt, resume, update, plugin activation and deactivation, and
cancel calls; the wallet read, after the invocation loop answers it, which answers an executor
shutdown with the routing miss so that the worker service retries it; the wait for initialization
after create; a scheduled invocation wake; and durable stream session reads. `Worker::try_get_last_known_status` answers a stopped status actor with the
routing miss when the shard was lost, with "Worker is being deleted" when a deletion owns the
generation, and otherwise with the actor's runtime error. `try_lookup_invocation_result` gives the
routing miss too but leaves the deletion's refusal to its caller, because its callers can hold the
instance lock. A wake refused this way is not acknowledged and runs again after its lease.
Interrupt refuses a generation whose deletion failed before `DurableStateRemoved` with "Worker is
being deleted" even while its status actor runs, as update and plugin changes do; a running
deletion answers as a missing agent. Only the
deletion's `OwnedWorkJoined` stage and executor shutdown stop the status actor of a generation that
is still reachable; a lost-shard retirement does not. Failures after the bind keep
their errors: a bound request holds a task token, so the deletion cannot pass `RuntimeStopped`
while it runs. External-tool sessions bind the same way after each acquisition. A call on an
existing owner must carry the owner's fingerprint and is pinned to it in every mode; a virtual
owner (`fresh_owner`) has no incarnation a caller can name, so a fingerprint with it is an invalid
request in every mode.
`ensure_existing_with_fingerprint` resolves identity and metadata, not execution readiness. A resolved
Worker with failed cleanup remains accessible to ordinary public Delete so the owning filesystem
generation can repair disposal. Startup and readiness still reject that retained failure. Delete
is owned by that worker: concurrent callers share its retained attempt result, a later call retries
only unfinished cleanup stages after failure, and successful cleanup retires active-worker and
open-oplog cache entries only for the generation being deleted. A stale `Arc<Worker>` therefore
cannot continue deletion against, or evict cache state belonging to, a replacement with the same
`AgentId`. The `DurableStateRemoved` stage calls `WorkerService::remove` with a closure that
requests `delete_all_snapshots` for the deleting incarnation right after the oplog delete, also when
the stored identity is gone or belongs to another incarnation. A fenced delete requests nothing.
The store's `delete_all` waits for the store work of the incarnation that began before it. A
delete of `delete_all` that got no answer can still land after it answered, so nothing writes a
scope after a delete of all its snapshots; each incarnation and each fork stage has its own
fingerprint, so nothing needs to.

The bounded unload result and final cleanup completion are separate facts. An unload timeout
permanently fails that deletion attempt, while module-owned cleanup continues. A later explicit
delete joins the retained completion, or retries a failed filesystem deletion through the owning
filesystem generation. Durable storage and cache authority remain fenced until verified cleanup
succeeds; old attempt handles retain their original error. Cleanup with no verifiable
owning-component repair remains a failure: successful filesystem deletion cannot erase an
unverified metering settlement, including `ObserverLost` during startup rollback.

For a resident owner, retained module-owned unload destroys the primary runtime, drains the
filesystem, settles final metering and releases the scheduler permit, then waits for the current
`OwnerToolOperations` registry to become empty before deleting the filesystem and reporting
successful unload. `wait_owner_settled` observes registry settlement; it does not join every
supervisor. Entity Store destruction and the filesystem close of each body remain separate,
necessary barriers.
`begin_generation` still rejects active operations rather than clearing them. Do not put this wait
in `EntityFence::drain`: its caller can hold an operation and would wait on itself. The existing
unload deadline observer may report `CleanupFailed` while retained final cleanup keeps waiting;
an early metering error can also report before this wait. Neither error permits successful
reconstruction. Startup cleanup without a resident owner skips the registry barrier.

Before awaiting startup filesystem cleanup, drop any filesystem context, worker context or Store
that owns open nodes. Cleanup drains those nodes; retaining one across the drain waits on itself.

Create, open, archival, fork-source reads, and deletion share the logical oplog's exclusive cold
lifecycle guard. Fork reads persisted source history without constructing an absent source;
only `ComponentAgent` sources are accepted. Oplog processors and external-tool owners are rejected before staging.
The complete hidden stage is published atomically into an absent target under its lifecycle guard.
Source and target guards are never held together, and publication releases the target guard before
resuming the child. Before the publication, a `ForkCopy` ticket copies the filesystem snapshots of
the source into the repository of the stage (`AgentSnapshots::agent(target, stage_id)`), and
`Copied::publish` gives the `StagePublication` that `OplogService::publish_staged` requires.
Attempts of one request share one copy. The fork cancels every update that the copied prefix
leaves open: one `FailedUpdate` per pending update in queue order, then one per manual-update
invocation that no `PendingUpdate` paired, with that invocation as its attempt index. The baseline of a fork is the record of the last
successful snapshot-based or snapshot-assisted update in the copied prefix. A fork refuses a
missing baseline after it reconciled; an export fork checks the source first. With filesystem snapshots disabled, the copy
copies nothing, so a baseline that names a filesystem snapshot is missing, and the fork is refused
the same way unless the reconciliation finds the target. A copy catches up with the source in rounds,
and each round copies its packs before its index files, so a pack that a prune removed ends the
copy before an index file that names it lands. Cancellation or failure may leave an unreachable
hidden stage; cleanup removes that stage's index and its filesystem snapshots, and never target
payloads or canonical state. Archival is routed through the
existing worker owner. A scheduled archive releases the
guard once its transfer is queued, while the oplog sweep holds it until the transfer finishes. No
lifecycle lock is taken for individual stream items, oplog reads, or replay steps.

`Oplog::stop_and_wait` closes admission and joins work associated with the actual open oplog
generation, including tasks belonging to older worker shells removed from the active cache.
Transport roots are cancelled and their children joined without waiting for client IO. Invocation
loops on this ordinary oplog-stop path are joined, not cancelled: their final commits, state
destruction, and panic cleanup must finish. Executor shutdown is different: it first fences the
captured oplog generations, then cancels executor-owned invocation and entity tasks as described
above, and joins their destruction before closing those generations.
Already-spawned metadata loads and attachment queries finish independently, so a suspended Store
cannot retain their locks; registration occurs once per spawned task, never on cached no-spawn
queries. A replay claim that such a task runs (`owned_access_claim`) and that waits for cursor
progress or an active body ends with `Interrupted(Jump)` once the owner's tasks are stopped: no
Store remains to move the cursor, so the wait must not keep retirement pending. Attachment queries
may spawn every time. Worker-state actors register once at construction and drain lifecycle jobs
before status jobs and the status flusher, including on ordinary worker drop. Final retirement
also joins oplog actors, payload uploads, archive transfers, and monitors.
An error is reported only after all owned work finishes. Deletion records that completion separately
so an explicit retry can remove storage without reusing a retained stop error; the original attempt
keeps its error. A later cold acquisition reloads persisted state rather than inheriting a stopped
generation's error.

A failure while creating or preparing the instance is durable health state, not only a resident-worker
error. The invocation loop commits `Error { kind: Recovery, .. }` before unloading and preserves the
underlying classification. Infrastructure failures do not advance the agent's semantic retry policy:
they remain `Retrying` without a semantic attempt limit. Known transient startup failures request
`RecoveryRequired`, so the durable loop backs off and reconstructs automatically while its callers
wait. Infrastructure errors that stop the loop instead retry on the next demand (invoke, resume,
scheduler activation, or shard reassignment).
Sandbox creation failures always request infrastructure recovery and retain rollback cleanup failures. Creation provisions an empty directory on the executor host; its failure does not establish a permanent fault in the agent or fail a pending update. After creation, filesystem startup preserves `FilesystemStorageError::is_terminal_failure`: permission denial, a read-only filesystem, invalid data and blocking-task panics fail the start with their cause instead of requesting unbounded recovery. `decide_seed_failure` selects a retry, a failure without invalidation, or invalidation through the effect policy and retry budget. Metadata reads invalidate the generation only for terminal storage errors. Both paths preserve the storage error, including a failed usage observation after a full-disk error. Permanent failures of a pending update take the outcome table's failed-update path with class `Operational`; transient filesystem failures retry the start. Cancelled blocking tasks retain infrastructure recovery. Rollback cleanup failures keep recovery classification and block startup until cleanup succeeds. Initial-file cache protection or sync failures return `Unavailable`; if removing the persisted file also fails, the error preserves both causes and the loader's cache directory owns the leftover file until shutdown cleanup.
Invalid components, exports, snapshot baselines, replay divergence, and other permanent failures are terminal.
An authoritative manual-update or promoted snapshot-assisted baseline that cannot be loaded is
terminal, because recovery has no compatible replay fallback. A payload download failure is
terminal for the manual-update baseline too; for the promoted snapshot-assisted baseline it passes
to the recovery path, which retries. Under a pending plain automatic update the baseline load
has the purpose `AutomaticUpdate`: a store failure of the payload retries (`RecoveryRequired`), and
a missing or undecodable payload fails the update with `UPDATE_REPLAY_FAILED`. The
ordinary invocation trap path commits `Error { kind: Invocation, .. }`. The status fold exposes the
kind with the failed/retrying status, so metadata and invocation admission agree after unload or
reassignment. A later startup appends `RecoverySucceeded` only when it fully completes
`prepare_instance` and an unresolved recovery error exists. Routine suspend/recovery writes no
success marker. Structured metadata reports the underlying `Failed`/`Retrying` status and
`last_error_kind: Recovery`; the human CLI table labels terminal recovery failures `Unavailable`.
A queued update still starts a terminally failed worker but does not cosmetically change that
durable health status until recovery succeeds.

Resuming an interrupted **active durable invocation** appends and commits the `Resumed` hint,
with the requester of a management resume, while the instance lock still proves the worker is unloaded. This happens only
after reading the worker's memory requirement succeeds and before changing the resident state to
`WaitingForPermit`. The status fold therefore changes `Interrupted` back to `Running` immediately,
even if permit admission is still blocked (for example while the interrupted invocation is parked
in a pending p3 wait). `Resumed` does not enqueue an invocation: the existing
`current_idempotency_key` identifies the invocation that reconstruction continues. A `Restart`
does not use this marker and retains its normal `Idle`/automatic-recovery semantics; ephemeral
agents retain their clean fail-stop lifecycle and never append it. Every other accepted management
resume (of a suspended, idle or retrying agent, a forced resume, or a resume of an interrupted
agent without running work) commits the status-neutral `ResumeRequested` hint with its requester
under the instance lock instead, before it starts or wakes the agent. A refused resume writes
nothing. The invocation loop ignores a `TryStop` suspension that is older than the last published
resume (`Worker::resumed_since`). Every start, also an internal one, takes its resume time before
it waits for the instance lock, and `start_if_needed_by` publishes that time only after the start
is accepted and its `Resumed` or `ResumeRequested` is committed, still under the lock; the publish
keeps the later of two times. A start that is refused (deleting, retired, monthly cleanup failure,
a failed start) or whose record does not commit supersedes no suspension. A suspension that the
loop decides while an accepted start commits its record goes ahead: its stop takes the lock after
the publish, and every stop for a suspension, also one
during instantiation, rechecks the resume after it (`restart_if_resumed_since`) and starts the
agent again; or the start waits for the stop and starts the unloaded agent. A management resume
runs its start in its own task (`Worker::start_for_resume`), so a request that the client drops
once it is polled, while the start waits for the lock or during the commit, still commits its
record, publishes and starts or wakes the agent. A record that the commit stored but whose
status report failed also takes its effect; the start returns the report error after it, as a
simulated crash does.

### Resharding, revocation and the oplog epoch fence

Registration, lease renewal, assignment pushes and revokes carry the number of executors with a stored lease, including executors with no shards. `ShardService::executor_count` reads the last accepted count without copying the assignment, for cluster-wide resource budgets. The count and shard set share the revision and manager-incarnation check. An accepted revoke updates the count and revision without changing lease expiry. An older renewal can extend the lease but cannot replace the count. Wire receipts reject a zero count before changing the assignment. The `golem_executor_count` metric reports the accepted count. The single-shard adapter reports one. The single-binary `golem` uses an embedded shard manager and receives its count. Registration does not remove elapsed leases first, so the count can stay high until housekeeping removes them and a newer snapshot reaches the executor. That reduces a divided budget; it does not grant ownership or change the epoch fence.

Two triggers retire an agent for its lost shard rather than reconstructing it here, and both go
through `Worker::interrupt_and_retire(InterruptKind::ShardLost)`, the one stop-and-drop path an
owner leaves by:

- **Assignment change.** A `RevokeShards` push (`grpc/mod.rs::revoke_shards_internal`), or any
  delivered assignment — an `AssignShards` push, the set returned at registration, or a lease renewal that
  corrects it, all through `apply_shard_assignment_effects` — that no longer holds the agent's
  shard or holds it at a higher epoch than the agent's oplog was opened at (another executor may
  have written to it meanwhile); a late check after construction uses it too. The reason names the
  trigger, not the condition. `apply_shard_assignment_effects` then calls the *other*
  `on_shard_assignment_changed` (`durable_host/mod.rs`, the `WorkerCtx` hook) to recover agents on
  shards held now, the opposite direction from a retirement. An agent retired for an epoch bump is
  reopened on this executor at the new epoch: by that recovery if it was in the running-workers
  index, otherwise by its next invocation. The recovery waits for a live lease.
- **Oplog epoch fence.** A durable agent's primary oplog asserts the epoch it was opened at
  whenever it appends or deletes entries. Each indexed-storage backend checks the epoch together
  with the write. PostgreSQL uses `FOR UPDATE`, SQLite uses `BEGIN IMMEDIATE` write transactions,
  and memory storage holds an entry lock. See `storage/indexed/` and `services/oplog/primary/`.
  The shard manager mints a new, higher epoch for each new owner, including a restarted executor
  process at registration, so a write from an executor that has lost the shard is refused rather
  than written (`OplogError::Fenced` / `OplogFence`, carrying the asserted and, when known, the
  stored epoch). This protects an assignment change this executor has not yet heard about, and a
  revoked lease it is still trying to renew. Once one write is refused the fence *latches*: every
  later add or commit on that handle is refused without a second round trip to storage. A write
  path that meets the refusal under the worker lifecycle lock records the kind in the owner
  retirement synchronously (`Worker::record_retirement`); the stop follows once that lock is
  released, and `stop_internal` hands the generation to `interrupt_and_retire(ShardLost)`, the
  one retirement that fails the waiters and drops it.
- **Archive transfer.** Opening the layered oplog records the owner's epoch on every archive
  level's own key (`services/oplog/fenced_stream.rs::FencedIndexedStream::opened`, used by the
  compressed levels and by the blob layer's fence) before the archive watermark is read, so
  an older owner's transfer either landed before the record,
  and the watermark covers it, or is refused after it. Each level asserts the epoch on its
  appends, trims and delete-when-empty, and the primary oplog asserts it on the trim that follows
  archiving (the `expected_epoch` of `IndexedStorage::drop_prefix`). A refused step ends the transfer
  (`multilayer.rs::BackgroundTransfer::run`): an append the storage turned away is not verified,
  so the new owner's history does not trip fail-stop validation, and a source whose entries were
  not archived is not trimmed. The refusal latches on the archive handle, `Oplog::fence` reports
  it for the whole layered oplog, and `archive` stops asking for more work. An open refused at the
  primary oplog, or at an ephemeral oplog's first level, records nothing on the remaining levels:
  the handle is finished and never writes them. An emptied level is
  removed with `delete_empty_with_epoch`, which keeps its epoch record: the owner keeps writing
  the level, and an older owner is still refused. A fully archived ephemeral oplog's emptied
  levels keep their records too: removing one would leave nothing that remembers the newest
  owner, and any older handle could claim the level again. Deleting the agent removes the
  records with it, so a transfer still in flight on an older owner cannot write the deleted
  agent's archive back. An ephemeral oplog's writer task latches a refused batch, and the next add or commit fails with
  it; the open-oplog cache replaces an ephemeral handle for an opener at a newer epoch, as it
  replaces a primary one.
- **Blob archive layer.** A blob level holds what a listing of the agent's directory finds
  (`services/oplog/blob.rs`, `blob/discovery.rs`): a chunk is the object
  `{agent}/{fingerprint}/chunk-{first}-{last}-{uuid}`, and its name carries its index range, so a
  listing never reads an object's bytes. The level's epoch record is a key in indexed storage
  (`IndexedStorageNamespace::BlobOplogFence`) that holds no entries; a writer checks it with a
  trim up to index 0 (`FencedIndexedStream::assert_epoch`), which passes only for exactly the
  recorded epoch and refuses an absent record. An append publishes each chunk at a fresh key in
  three steps: one request reserves the key with zero bytes
  (`BlobStorage::reserve_archive_chunk_once`), the writer checks its epoch, and it replaces the
  reservation only while the key still holds it (`replace_archive_chunk_reservation` with the
  reservation's validator). A writer that records its epoch at an open first settles the level:
  it retires every zero-byte reservation (replaces it with a one-byte marker, then deletes it),
  so the replacement that a former owner may still send cannot land after the new owner reads
  the archive. A writer whose check passed reserved its key before the newer record, so the
  settling listing sees it. Deleting the agent retires the `Create` chunk (see the existence
  anchor below), removes the record, then the directory, which removes any reservation still on
  its way. A replacement whose answer is lost is read back: the
  chunk landed, or the writer retires its own reservation before it reports the failure. A
  listing ignores objects of at most one byte and names that are not chunk keys. A repeated
  transfer can publish the same entries twice; reads keep one entry per index. A trim checks the
  epoch, then deletes the chunks that hold only entries up to its index; a failed delete fails
  the trim, which is retried. PostgreSQL and SQLite store oplogs and their epoch records. Redis holds only cache namespaces and cannot hold indexed storage or persistent key-value data. Losing Redis does not remove agent state.
  Do not use a SQLite cache with `KVStoreSqlite` blob storage. This combination can store durable blobs in the cache database.
- **Existence anchor.** The agent exists while some layer can read its `Create` entry, index 1
  (`MultiLayerOplogService::exists` reads it); entries without it do not make an agent. A blob
  level stores `Create` alone in its own chunk `{agent}/{fingerprint}/chunk-1-1-{uuid}`, which
  carries a pin counter (`CompressedOplogChunk::pin`). A delete works from the lowest layer up,
  so the first layer it removes holds `Create` (a transfer moves the oldest entries down). Every level first
  records the delete's epoch, as an open does (`FencedIndexedStream::delete`; a release, or an
  executor that never opened the level at that epoch, left no such record), so a newer owner's
  record refuses the delete before it touches the level. A compressed level then removes its key
  with `delete_with_epoch` at that epoch. The blob level checks the epoch with a check that
  writes nothing, replaces each `Create` chunk with the retired marker only while the chunk holds
  the bytes that the delete read with their validator (`BlobStorage::get_archive_chunk`), and
  removes its fence record at that epoch before it removes the directory. A writable open of the
  blob level pins the anchor after it settles reservations: it rewrites each `Create` chunk with
  its pin counter raised, so its bytes and validator change (an S3 ETag is the MD5 of the
  bytes). An older owner's delete that passed its check before a newer owner's open therefore
  finds the anchor changed, checks the epoch again and is refused with `Fenced`, having removed
  nothing. When the delete's retirement lands between the open's read of the chunk and its pin,
  the pin finds the chunk retired and fails the open, and the delete stops at the newer record
  with the rest of the level in place. A delete that retired the anchor first, and stopped, leaves debris of a deleted
  incarnation: an open finds no agent, and a create that is not known fresh, durable or
  ephemeral, and that finds entries or chunks but no anchor removes them first
  (`MultiLayerOplogService::remove_debris`), under its epoch recorded on every layer, so the new
  incarnation shares no index with them. Until such a create, the debris stays: the oplog
  entries, the epoch and retention records, the promises and the filesystem snapshots of the
  deleted incarnation. The worker service's delete reads the agent's metadata first and answers
  `NotFound` for an agent without an anchor, so a second delete does not remove them, and the
  promises stay orphaned even after a create, because they are keyed by the deleted
  incarnation's fingerprint. First
  admission after a delete is open to any epoch, as before: a constructor of an older owner
  creates a new incarnation, and the newer owner's next open reads it and fences the older one
  from then on.
- **Layout rules of the layers.** The existence anchor, the transfers and the listings rely on
  these rules. A change to them, such as an oplog cut that moves `Create` out of the layers,
  must change the anchor with them.
  - A layer holds `Create` alone, or in one contiguous run from index 1
    (`validate_transfer_source` in `multilayer/transfer.rs` accepts one run).
  - Only a transfer trim (`drop_prefix`) and a delete remove the chunk that holds `Create`.
  - The directory `{agent}/` of a blob level holds one directory `{agent}/{fingerprint}/` for
    each incarnation, named by the agent's fingerprint (`incarnation_directory` in
    `blob/discovery.rs`). An incarnation directory holds only chunk objects, their reservations
    and small named records, such as `retention`. Every listing of the agent pages through
    `{agent}/`, and a scan charges each of its keys, so larger data of an agent goes to a
    namespace of its own.
  - A writer reads and writes only its own incarnation directory, and a read that does not know
    the incarnation takes the one with a published `Create` chunk
    (`discovery::current_incarnation`).
  - A blob-level delete removes only the directories of the incarnations that it deletes
    (`ArchiveIncarnations`): the deleted one for a delete of the agent, every other one for the
    debris removal of a create. Once its fence is gone, a newer owner can record its epoch and
    publish, but only in its own directory, so a late delete never removes a newer incarnation's
    chunks or `retention` record (`BlobOplogArchiveService::delete`).
  - The blob record `{agent}/{fingerprint}/retention` holds the retention of the released
    incarnation only. A release whose handle has no retention record removes it
    (`OplogArchive::keep_released_retention`).
- **Archive write claim.** The epoch alone does not tell two incarnations apart: an agent deleted
  and created again with the same ID can get the same shard epoch, and a request of the old
  incarnation's transfer that lands late would then append its entries to the new incarnation's
  compressed level, or trim the new incarnation's primary oplog. So a transfer from the primary
  oplog, and a transfer between levels while the primary handle lives, first takes the agent's
  archive write claim (`Oplog::acquire_archive_claim`), before it reads its source: fresh bytes
  written to the `ArchiveWriteClaim` key with `compare_and_swap_archive_claim` under the primary
  epoch, taking over any claim a stopped transfer left. Its appends into an indexed level
  (`IndexedStorage::append_if_archive_claim`) and its source trims
  (`drop_prefix_if_archive_claim`) check the epoch, the claim and the write in one atomic step,
  and the transfer removes the claim at its end. A transfer that is aborted or crashes leaves its
  claim until the next transfer takes it over or the agent is deleted. Deleting the primary oplog
  (`delete_with_epoch` on its `OpLog` key) removes the claim in the same step, so a request still
  on its way writes nothing. Blob chunks need no claim: the delete removes the incarnation
  directory that holds every key that the stopped transfer reserved, so a late replacement finds
  its reservation removed. A transfer between levels after the primary handle is gone runs
  without a claim, under the level fences alone.
- **Release of a fully archived oplog.** The drop of the last holder of a `MultiLayerOplog` that
  writes as the owner of an epoch, and that no retirement, executor shutdown, delete or fence
  stopped, releases the agent's indexed storage rows when every entry lies in the bottom blob
  level (`MultiLayerOplog::release`, `services/oplog/multilayer/handle.rs`). The transfer task
  holds the handle only weakly, so the handle drops with its last holder. The release checks
  that the primary oplog and every compressed level hold no entries. Then it moves the retention
  record: the blob level confirms, with a check that writes nothing, that its epoch record still
  holds the handle's epoch, and stores the record at `{agent}/{fingerprint}/retention`
  (`OplogArchive::keep_released_retention`); only then is it removed from
  `AgentOplogRetention`, and only while it holds what the release read. A handle that a newer
  owner replaced, or whose agent another executor deleted, stops at that check and writes no row
  back. Then each level's epoch record goes with
  `delete_with_epoch` at the handle's epoch (`OplogArchive::release_rows`), and the primary
  oplog's `OpLog` key goes last with its record and its archive write claim
  (`Oplog::release_rows`): a missing primary record marks a finished release. A newer owner's
  record refuses a removal; a release that fails after it removed the retention record stores
  the record again unless a writer stored one in between. The handle's close completion waits for
  the release, and an open of the agent in this executor awaits that completion under the
  lifecycle lock, so no open runs during a release. A release that stops part way leaves rows
  without entries, which reads and opens treat as before; the next close of the agent removes
  them. Without a retention record in the key-value storage, `RetentionOplogService` takes the
  retention of the base service, and `MultiLayerOplogService::retention` reads the blob level's
  record when the primary oplog holds no entries (`OplogArchiveService::released_retention`). A
  writable open reads the record after its inner open, which waits for a release, and stores
  the retention that it found only in the archive in `AgentOplogRetention` again
  (`restore_oplog_retention`), because the agent writes rows again. A cold read of a
  released agent writes nothing. An archived agent that stays loaded keeps its handle, so its
  primary record and the epoch records of its levels stay until it stops (memory pressure stops
  a loaded idle agent; the idle-expiry sweep drops only unloaded ones). Test on PostgreSQL with
  S3: `archive_footprint.rs::archived_agents_keep_no_rows_in_postgres`, which counts every row
  of the key-value, indexed and scheduler schemas. An agent with a wake that is still due is not
  fully archived: a scheduled invocation is in the oplog, but its `WakeInvocation` row stays in
  the scheduler storage until its deadline, because nothing else loads an unloaded agent then.
  The same holds for the other timers of an agent (`Resume`, `StartPendingWork`,
  `ExpireDurableStreamSession`, `DeleteFinishedInvocation`).

Recording a `ShardLost` retirement cancels `owner_retirement_requested`, so every owner write gate
refuses at once, fences the durable stream producer, and stops the `AgentStatusFlusher` and
`StatusCheckpointer`: those are unfenced key-value writes that belong to the new owner, and a stale
one could overwrite its status or drop the row its crash recovery relies on. The retirement then
stops the agent, drops it from this executor's `ActiveAgents`, and answers its waiters and callers
with `ShardingNotReady` (`Worker::retirement_error`) rather than an in-place restart or a cached
result, so the worker service refreshes its routing table and retries on the owner. Entries still buffered are committed only if
storage still accepts this executor's epoch, so the oplog holds nothing the new owner has not
seen. An invocation still pending in this executor's queue when it gives up is failed the same
way: with a retriable error and no cached result, never with a result the queue happened to
already hold, so a client retry runs it exactly once, on the owner. A deletion refused by the fence
fails with the routing miss and stays cached in `Deleting` with the stages it completed, so a retry
here is refused at entry and repeats no remote effect; the generation is evicted once the shard has
left this executor. Stream cleanup confirms the epoch before it reaches any other agent, because a
re-run (after a restart, or on another executor) finds its fenced records already written. `WorkerService::remove` confirms the epoch (`OplogService::assert_owning_epoch`)
before removing anything, and deletes the oplog after everything it can rebuild. A revert commits
its `Revert` entry with `commit_oplog_and_update_state`, so a refused commit gives `OplogFenced` and
deletes no filesystem snapshot; the caller retries on the new owner. See `crash-matrix.md` for the fence's
failure modes and `services/active_agents/mod.rs` for the sweep that retires agents on an
assignment change.

## Oplog model

Entries are positional or hints (`OplogEntry::is_hint()`). Replay consumes positional entries in
order and skips hints. Key kinds:

- `Start { parent_start_index, observational_owner, request, span_started }` paired with
  `End { start_index, response, span_finished, span_attributes }` or
  `Cancelled { start_index, partial, span_finished }`. A call is identified by
  its `Start` index; `End`/`Cancelled` is its *terminal*. A terminal is *visible* when it lies
  below the replay target and outside an operator `Revert`-skipped region
  (`has_visible_terminal` / `visible_terminal_record`, `replay_state/cursor.rs`). RDBMS transaction
  protocols retain request-less `<scope:transaction>` Start/End pairs. A P3 HTTP response body
  uses its actual `consume-body` call as its parent. Neither creates a generic batched scope;
  nesting uses `parent_start_index`, and invocation ids distinguish concurrent calls.
- `AgentInvocationStarted` opens an invocation; its terminal ends it on the settled path, and
  `AgentInvocationSettled` (hint) closes it when the result was recorded at the export's return.
  `PendingAgentInvocation` (hint) is the durable queue entry.
- `CompletionDelivered` / `CompletionDiscarded` (hints, always after their `End`) record the
  guest-observation boundary of an accessor completion.
- `HostStreamFrame` (hint): a frame of a host-owned stream (e.g. a p3 HTTP request body) attached
  to its owning call by `parent_start_index`; consumers find frames by scanning, interrupted
  recordings need no closing entry.
- Operator `Revert` metadata marks deleted history without relocating entries.
- Remote transaction phase entries (`BeginRemoteTransaction`, `PreCommitRemoteTransaction`,
  `PreRollbackRemoteTransaction`, `CommittedRemoteTransaction`, `RolledBackRemoteTransaction`)
  are `hint: true`, not call terminals. The raw begin entry requires `original_begin_index`:
  the owning transaction scope's `Start`. The scope's durable `End` response is
  `HostResponse::GolemRdbmsTransactionTerminal { outcome }`; phase hints do not replace it.
- `PendingUpdate`, `SuccessfulUpdate`, `FailedUpdate`, `Snapshot` (hint).
- Lifecycle hints: `Suspend`, `Error`, `RecoverySucceeded`, `Interrupted`, `Resumed`, `Exited`,
  `Restart`, `SimulatedCrash`, `ResumeRequested`.

Hints are skipped by `skip_forward` (the physical cursor moves past them, but
`last_replayed_non_hint_index` does not), take part in no `Start`/terminal pairing, and never
satisfy a claim. Operator cuts do not relocate retained entries; call identity remains its own `Start`.

Span lifecycle is metadata on ordinary durable operations, not a second positional protocol.
There are no standalone `StartSpan`, `FinishSpan`, or `SetSpanAttribute` entries. Replay first
claims the operation by its invocation id, function name and owner, then the owning host path
restores `SpanStarted` and applies `SpanFinished` or successful attribute updates. Span ids,
timestamps, parents, and links never select a claim, and the generic cursor performs no
span-specific terminal-tail consumption. Long-lived resource and guest spans therefore open on
one operation and close later; a span lifetime never keeps the opening durable call open. An
explicit `span.finish` closes through a short local operation. Releasing a host resource whose
only durable content is its span (`wasm-rpc`, `span`, and HTTP response drops) or an in-memory reservation
(`cache::vacancy` drop) is not a durable call: a garbage-collected guest, or a heap restored from
a snapshot, releases handles at points that differ between runs, so such a release must not take
an invocation id or a replay position. It deletes the table entry and finishes the span in
memory; a live Store with a recorded opening also appends a `SpanClosed` hint naming the opening
`Start`. Replay never claims the hint. HTTP closure also checks whether the send terminal already
closed the span. A drop that terminates a real durable call (an un-awaited RPC/cache future, a
cache fill, an open transaction) keeps its recorded terminal. A replayed drop must not await that
terminal on the guest thread: the guest may drop the handle earlier than recorded, before an
entry only the guest can consume, or in an earlier invocation. A runtime-owned task awaits the
resolution without holding the guest. Only passive sibling-history waits release tail activity;
queued and running cursor work remains active through invocation settlement. It validates the operation's
terminal kind; a cancellation cannot consume a successful result. If the recorded run never
terminated it, continuation waits for the natural replay tail, then performs the live disposal
under the original call. A replayed cache-fill handle can outlive the Store's published transition
to live. Its later drop repairs under that published authority without waiting for another
invocation; completed entity replay stays non-live and cannot take this path.
Durable input cancellation likewise waits outside cleanup drains and
producer drop polling. An exact source terminal also satisfies input disposal, including a
terminal supplied by session finalization without a consumer cancellation intent. Inspection
consumes no guest read. Missing cancellation requires the normal published-live transition and
attachment admission; producer mutation admission alone does not authorize replay continuation.
The Store applies pending replay events before forwarding cancellation. Admission failures return
through the cleanup queue with their original trap context. Completed entity replay still rejects
an unrecorded effect.

Disposal admission refusal identifies the persisted session, binding and cancellation role, or
the tool attachment. It overrides a terminal supplied by later owner finalization. Since GC need
not run again, reconstruction also restores the refusal at the recorded owner boundary after
earlier real calls and guest observations have replayed. It neither requires another destructor
callback nor permits a different read or call to satisfy retained history.

Refusal readiness uses `AgentStatusRecord.entity_replay_progress`, folded incrementally with
the status. Completed entity boundaries freeze the terminal and last required entry; open scopes
retain the routes needed to continue a later fold. Replay installs horizon-covering evidence
through the FIFO repaired-status path before exposing its generation or an extended target.
After the startup commit, both generation installation paths take the replay horizon from the
same repaired-status snapshot that supplies the entity evidence. They do not sample the mutable
oplog tip: it can include an append that the status has not folded yet.
Readiness checks read no oplog entries or payloads: they require the matching boundary, cursor
progress through its watermark, no retained Start in the entity subtree, and acknowledged guest
delivery without a latched failure. Missing evidence is not readiness.

GC timing does not permit a different sequence of consumed reads. An idle stream endpoint may
disappear before or after another host call; an awaited JS read retains its native handle until
that read settles. Do not weaken completion validation to accommodate a test that replaces a
recorded read with an explicit cancellation.

Invocation finalization attempts cleanup before closing the parent, but a cleanup failure does
not skip parent closure or child settlement. Failure election and settlement run inside the Store
driver, retaining their futures across secondary Store-task errors. Settlement waits for election;
the Store still drives terminal continuations that a pending election needs. An already committed
entity terminal is published before retained-resource cleanup, so cleanup cannot wait for its own
terminal selection. Its call-graph registration stays until cleanup succeeds or owner-failure
cleanup drains it. Classify retained error chains before transport conversion; preserve the original body
failure and its retry metadata over secondary cleanup errors. Shard loss remains authoritative
over later cancellation and an earlier ordinary owner failure. A typed snapshot divergence must
remain recognizable after the old generation's deferred admissions have settled.

`AgentInvocationStarted` records the executing context, including the invocation span added by
the invocation loop, for every invocation kind. The live hook passes that context explicitly to
the oplog writer; it must not derive it from `AgentInvocation::into_parts`, which synthesizes a
fresh context for oplog-processor invocations. Replay restores this recorded stack before guest
execution so HTTP, RPC, and guest span parents resolve to the same ids as in the live execution.

## Durable host call lifecycle

Two-step callers use `DurableCallSession::begin` (returning `BegunCall`) → `BegunCall::resolve` →
`ResolvedCall::{Live, Replay}` (`concurrent/call/`). Only the `Live` branch performs
live-only authorization and request preparation before `start_live`; `BegunCall::is_live`
is private so callers cannot choose a branch before resolution. `Replay` consumes the recorded
result or repairs an admitted incomplete call without re-authorizing. Resolution may finish a
guarded replay-tail transition and refresh authority capture. Snapshot calls remain unpersisted;
resolving one as `Live` does not publish Store liveness or lift snapshot restrictions.

Accessor and direct (Store-holding) calls build the same `BegunCall` (`DurableCallSession::new_begun`)
and resolve it through the one `BegunCall::resolve_against_history` (`concurrent/call/claims/mod.rs`).
It claims the recorded `Start`, or continues live at the replay tail. When the replay target grew
while the transition was settling (`BeginReplayToLive::ReplayResumed`), it claims again, so the
call replays the `Start` the grown target covers instead of failing. Both paths append the live
`Start` through `append_start`. A call whose request or identity depends on its own `Start` index
(RPC keys, schedule IDs, runtime card IDs, transfer IDs) builds the request in the
`start_live_at_index` callback; there is no separate begin index.

Every nondeterministic host function goes through `begin_durable_function` /
`end_durable_function` (`durability.rs`). Concurrent (p3 accessor) calls and direct
(Store-holding) calls run inside a `DurableCallSession` (`concurrent/call/`) with the same
`Start`/`End` shape.

`concurrent/call/state.rs` owns the session lifecycle through consuming handles. The session's dynamic boundary extracts an `ExecutingCall` or `ReplayCall`, returning an error on the wrong phase. `ReplayCall::begin_resolution` consumes the claim and returns its receiver plus a `ResolvingReplay` that owns cleanup across the await. Only that handle can accept a terminal, park for guest drop, or enter `RepairPendingCall`. Pending repair owns a permit before awaiting protocol readiness, so that wait blocks snapshot admission. Successful readiness returns an `ExecutingCall`; this is session-local execution, not permission to perform external effects before Store liveness is published.

Each handle owns a `CallGuard` with its cleanup obligation and permit. Extracting a handle leaves the session released; the extracted guard now handles cancellation. Resident sessions supply fresh drop metadata at destruction; extracted handles capture it at extraction. An `ExecutingCall` owns recorded request-upload tracking or unrecorded snapshot execution. Its consuming terminal methods release unfinished-call cleanup before fallible persistence, while retaining the resources in `ReleasedCall`. Released means cleanup was released, not that an `End` exists. Active recorded Drop transfers its permit to the deferred drop event. Readiness failure releases the preparation permit immediately. Keep the terminal guard and completion-delivery state machines separate.

Live (guest-facing accessor path): append `Start` eagerly → run the live action → append `End` (or
`Cancelled`) → hand the result to the guest → append `CompletionDelivered` (or
`CompletionDiscarded` if the guest dropped the completion unread). The serialized direct path
has no markers: its result is delivered when the host function returns. A trap while a call is
in flight leaves `Start` incomplete (`abandon_for_trap`); a trap never writes `Cancelled`.

**Owned starts.** The guest may cancel a pending accessor call at any point, including during its
start (drop-event drain, boundary synchronization, `Start` append or claim, session construction).
So that the oplog does not depend on where the cancellation found the start, every accessor entry
point (`start_access*`) captures the call's identity in the guest's call and runs the start in an
owned store task (`OwnedAccessStart`) when the accessor belongs to a guest-visible subtask. The
task always appends or claims the `Start`; if the guest has dropped the call by then, it drops the
session, and the drop policy records the call as if the guest had dropped it right after its
start. A live call is prepared in the guest's call, so it counts as in flight from then on. The
task holds a tail-work activity and races the worker's interrupt signal. Request builders run in
the task and receive its accessor. Calls made by host-owned tasks and host-internal calls start
inline. The start never waits on guest progress; authority waits inside request builders wait on
card-authority recovery only.

**Host-internal results** use `DurableCallSession::invoke_host_internal_access`: Start/End
remain durable and identity-validated, but End returns the recorded result directly to the host.
There is no guest-terminal observer, delivery token, delivery/discard marker, or markerless
replay-tail gate. A Store-holding reader must never wait for progress whose only producer needs
that Store's event loop. P3 `monotonic-clock::wait-for` records its outer Start first and owns the
internal `now` read as a child. It resolves the outer replay before the child: a cancelled outer
wait parks without issuing the child, while an incomplete outer wait owns cancellation cleanup
before reconstructing the deadline from recorded `now + duration`. A completed outer requires
a recorded completed child. Cancelling after the child's End settles the outer wait without an
internal delivery marker. Only the outer wait has a real guest-delivery boundary.

A `wait-for` that the guest dropped records `Start` and `Cancelled { partial: None }`, with
whatever prefix of the `now` read the host reached in between (nothing, an open Start, or a closed
one). Its claim sets `AccessClaimOptions::host_internal_calls`; when the claimed Start's
replay-visible terminal is that `Cancelled`, the claim registers the Start as a replay-inert
subtree root (the custom-invocation mechanism), so the recorded `now` read is drained whether or
not the replayed host task reaches it. `invoke_host_internal_access` refuses an owner started
without `host_internal_calls`. Tests: `tests/tool_streaming/dropped_waits.rs`.

P3 timers always return `STARTED` before successful guest delivery, even for zero-duration or
expired waits. Both live execution and replay yield before completing the outer timer. `wait-for`
yields after deriving its deadline from the recorded clock read, so the yield does not restart
the duration. Otherwise an inline live timer could record its delivery before a direct P2 call,
while replay returns `STARTED` and enters that Store-holding call before it can deliver the timer.
The direct call would wait behind a guest boundary that its own Store ownership prevents.

Replay: claim the matching `Start` (`StartClaim`: invocation id, function name and kind),
resolve its terminal through `ReplayStarts` under the cursor lock, then classify with
`classify_replay_resolution` (`concurrent/call.rs`), which is total and shared by guest-delivery paths:

| Recorded | `ReplayedResolution` | Guest handoff |
|---|---|---|
| `End` + `CompletionDelivered` | `Delivered`, `AtMarker` | released exactly at the recorded marker boundary (`ReplayDeliveryBarrier` holds the cursor gate) |
| `End`, no marker (guest-facing accessor) | `Delivered`, `AtReplayTail` | crash after host completion, before observation: withheld until the cursor drains (`await_natural_tail_end`, `replay_state/resolution.rs`), then delivered live-armed; the effect is **not** re-run |
| `Cancelled { partial: Some }` | `Delivered`, `Immediate` | recorded partial response available without a delivery-marker gate; this is not permission to change guest observations |
| `Cancelled { partial: None }` or `End` + `CompletionDiscarded` | `Undelivered` | no value reached the guest; accessor delivery stays pending, while resource disposal may resolve the recorded terminal in a runtime-owned task without blocking guest progress |
| `Start` without terminal | `Incomplete` | see below |

These classifications describe completion delivery, not deterministic resource-release timing.
GC and snapshot restoration can move an unobserved handle's drop. Deferred cancellation must
preserve its original call identity and terminal kind; a missing terminal permits live disposal
only after the natural replay-to-live transition. A recorded partial response is distinct from
an unread cancellation, and actual guest observations must still be reproduced.

**Custom durable invocations** (`golem:durability/durability.begin-custom-durable-invocation`,
`durability.rs::begin_custom_durable_invocation`) wrap a whole guest block as one logical durable
operation. Completed: the recorded root result is returned and the body does not run (nested
entries are consumed as a replay-inert subtree). Incomplete: the block goes live under its
original root `Start` and the **whole body re-runs**, re-recording nested calls as new physical
`Start`s. This is the one ordinary durable path where a completed nested effect legitimately
repeats; the block author owns its idempotency (`reference/timelines.md` §15,
`tests/durability.rs::custom_durability_crash_mid_live_invocation_reexecutes_whole_body`). A root
custom invocation of an entity body records the entity invocation `Start` as its
`parent_start_index` (and claims with it), like every other durable call of that body, so replay
can tell it from a top-level call of the primary; the custom tree itself (invocation ids, child
initiation) keeps using the custom parent.

**Asynchronous custom completion uses the ordinary delivery protocol.** Rust async combinators
await `begin-custom-durable-invocation-async`, which reserves the identity before yielding but
does not install a live execution scope. The borrowing guest wrapper installs that scope around
each body and finish poll, response conversion, and destruction. Once the body completes, `finish-async`
borrows the live resource and persists `End` through an owned append/commit task. Its
`CompletionDelivery` retains the terminal receipt across cancellation: guest cancellation records
`CompletionDiscarded` only after a successful `End`; Store teardown leaves it markerless and
drains accepted persistence. The SDK retains the resource and scope until finish completes or is
cancelled, destroying any undelivered result before dropping that resource.
Completed replay returns the recorded bytes through `AtMarker` or `AtReplayTail` without running
the body. This reproduces outward completion order, not the skipped body's polls or internal
entries. A completed sibling therefore cannot return early and change a later root call's ordinal
while another sibling remains incomplete. Sync combinators retain the direct begin/finish path.

**TypeScript scope integration:** `durableAsync` follows the Rust order: async begin, then
`enterLive` from wasm-rquickjs's `wasm-rquickjs:custom-invocation-context` in the parent's scope,
then the body, `finish-async` and the drop under the child token, then `close`. The runtime's
promise hook, timer and callback wrappers and import-bridge wrappers capture the scope at
registration or initiation, install it around each job, poll, sleep and drop, restore the previous
scope afterwards, and restore the root before control returns to the host. A parent finishes only
after the operations that started inside it have settled; an operation that begins after that wait
ended begins in the nearest enclosing scope that still waits, or at the root. A closed token
resolves to its nearest open ancestor, or to the root, and never installs its stale snapshot.
`durable` is sync-only.

**Effect scope integration:** each fiber carries its custom scope token in `CurrentCustomScope`
(`sdks/effect/src/internal/customScope.ts`). A composed `Tracer.context` hook swaps the
`wasm-rquickjs:custom-invocation-context` token for each run segment, and the runtime carries it
across the Promise jobs, timers and import calls that the segment creates. Concurrent fibers are
supported. A parent finishes or drops only after its registered children close; escaped work runs
in the nearest open ancestor or the invocation root. Agent, tool and middleware entries install a
scheduler that yields through Promise jobs. The default `setImmediate` yield is a root
`monotonic-clock::wait-for` call, which replay of a completed operation does not repeat, so its
unclaimed `Start` stopped recovery (`tests/durability_effect.rs`).

**Non-Rust SDK limitation:** MoonBit custom combinators support
sequential and properly nested execution only. Their scope remains installed across suspension.
An async/blocking body may wait for host calls when no unrelated guest work runs during the wait.
Do not overlap it with sibling continuations, including ordinary host calls: their effects can
become observational entries owned by the wrong custom operation, causing incorrect replay or
invocation failure. Misuse is not reliably detected. Await nested operations; do not detach work.
Stop and join outstanding work before the body exits, including on failure or cancellation. A
fail-fast join does not necessarily wait for surviving siblings, and eventual joining does not
make concurrent custom scopes supported. This restriction does not apply to ordinary built-in
durability outside custom operations, to the Rust poll/drop scope integration, to TypeScript's or
Scala's `durableAsync`, to Effect's fiber-local scopes, or to Go. Scala uses async begin, `enterLive`, `finish-async`, drop and `close` through the
`wasm-rquickjs:custom-invocation-context` module, and its `GolemExecutionContext` captures the
scope when a `Future` callback is registered (`ExecutionContext.prepare`), not when its source
completes. A Scala parent finishes only after its nested operations close and no task that
`GolemExecutionContext` submitted in its scope waits to run; it is then sealed (`DurableScope`),
and an operation started in a sealed scope begins and enters in the nearest admitting ancestor,
so host and SDK agree on its parent. Callbacks run by
other execution contexts, and work escaping an outermost operation, are not attributed to it.

**Go custom operations** (`sdks/go/golem/durability.Run`, `internal/cdctx`) use async admission
like Rust. The golemcloud/go runtime calls a switch hook whenever the goroutine about to run has
another host context, and `cdctx` exchanges the task's context slot there; each scoped goroutine
owns one snapshot handle while parked. Goroutines started in a body, and `time.AfterFunc`
callbacks of its timers, inherit the scope, and `Run` waits for them before `finish-async`. An
`iter.Pull` coroutine runs as part of the goroutine that switches to it: `coroswitch` hands over
the switching goroutine's context and domain, whoever created the iterator. Because a completed
body is skipped on replay, runtime state shared by every goroutine would carry the body's effects
out of it. The runtime therefore makes no host call for itself on wasip1 (the
scheduler, GC and scavenger read the latest clock reading the program made; a receive or select
on a timer channel that is in no heap reads the clock itself), and each operation
runs in its own runtime domain: its own clock (advanced only by reads in the domain and by the
domain's recorded `wait-until`), timers heap, and random state seeded from its parent's stream on
both the live and the replay path. go-pkg arms one clock wait per domain, in the domain's host
context. Heap addresses are not isolated. Tests:
`golem-worker-executor-tests/tests/agent_sdk_go/custom_durability_concurrency.rs`.

`Incomplete` (`prepare_incomplete_live_repair`): the handle switches to live completion of the
*existing* `Start` — no second `Start` is appended. The four function types are `ReadLocal`,
`WriteLocal`, `ReadRemote`, and `WriteRemote`; nesting comes only from explicit
`Start.parent_start_index`, never from a type payload or temporally open sibling call.
Top-level incomplete calls repair in place. Ambient entity lineage records ancestry and keeps
ordinary calls' own call-local repair; it grants no permission to explicitly parented protocol
children. An explicit child requires its protocol owner's explicit
`AccessClaimOptions::incomplete_repair_authorized_by_scope` decision, including when the owner
records typed resource loss rather than repeating an effect. An unauthorized child reaching
generic repair is an invariant error naming the function and Start index. `ScopeReplayRecovery`
retains the protocol owner's recovery/readiness decision. There are no extra generic scope
Start/End records; demand streams retain their actual parent call session, and RDBMS retains
its transaction protocol Start/End. Snapshot and checkpoint admission use the in-flight live
call counter, including permits owned by open transaction protocols.

Authorization and protocol readiness precede live publication. Terminal refusal abandons replay
for failure (`authoritative_replay_failure`), not publication over sibling history. Never rewind
or discard another task's history. A typed-loss End belongs to the original Start: HTTP without
resend returns `http-response-incomplete`, RDBMS `resource-lost`, and TCP `connection-broken`
(P2 TCP `connection-reset`, because P2 has no `connection-broken` code).
UDP `ReadRemote` instead re-executes receive after rebind.

**A denied call records its denial.** When the host denies a live call before it runs, the call
writes its `Start` with `denial` and an `End` that holds the pair's denied response
(`BegunCall::start_live_denied`, `DurableCallSession::invoke_deniable_access`, or
`AccessClaimOptions::denial`). The operation never runs. A pair declares its denied response with
`denied = ...` in `host_payload_pairs!` (`DeniablePair::denied`); the response depends only on the
recorded request and the denial, so live execution and recovery produce the same value. Replay of
a denied `Start` without a terminal does not return `Incomplete`: the session appends the denied
`End` and returns `Replayed`. A crash between the two entries therefore cannot run the denied
operation. Call sites keep their replay branch free of authorization.

Accessor permission checks belong to owned call initiation (`AccessPermissionCheck`), after the
claim establishes that the call is new and before its immutable `Start`. Store liveness alone
cannot classify a call: new work can reach the replay tail before live publication, and historical
retained Starts can be claimed after publication. Claimed calls keep their recorded decision;
only new calls authorize, including incomplete entities continuing beside sibling history. HTTP
quota admission follows authorization in the request builder, still before `Start`, and preserves
typed quota traps. Denied calls and historical claims do not consume HTTP quota.

**P3 HTTP recovery is call-local.** `client::send` records `WriteRemote` for all methods
(`p3/http/send.rs`). Every method uses `Cancellable`: a guest drop records `Cancelled` and
replay never resends that cancelled call. Only crash-like loss leaves an incomplete send.
Request-body intake continues while replay resolution waits, so a streamed writer can reach its
next durable call. A trap leaves the Start incomplete, never Cancelled.
Each HTTP send reserves its key position synchronously before its first await, in guest import order, through `IdempotencyKeyPosition`. Admission and completion order can differ on replay. An eligible denied send reserves a position too, but sends nothing. A guest key or disabled injection reserves no position. Managed headers use the captured position once after Start admission, before replay resolution, even for a recorded HTTP error or an incomplete-call repair. No later branch advances the key position.
A crash before the response headers therefore completes the recorded send
`Start` in place (same index, same derived idempotency key, the deterministic guest re-produces
the request body) and keeps every operation recorded next to it. The response body's
`P3HttpClientConsumeBody` parent chooses owner-authorized re-execution only after request-body
readiness, or `ScopeReplayRecovery::CompleteWithLoss` when no reconstructable resend exists.
On replay its original Start is retained and its recorded chunks replay to the guest. Without a
resend, the live tail ends with `HttpResponseIncomplete` under that original Start. With a resend,
the first live demand continues the body (`response_body.rs::resume_recorded_response`): nothing delivered means
a fresh re-issue of the recorded request; a delivered prefix means a re-send with
`Range: bytes=<delivered>-`, accepted as a `206` continuing at that offset or as a full response
whose prefix is byte-identical to the delivered bytes (a blake3 digest accumulated over delivered
chunks, on both the replay and the live path). A request that carries a guest-set `Range`
header is re-sent unchanged and any successful response is accepted only through the same
prefix verification. Anything else ends the body with
`ErrorCode::HttpResponseIncomplete` after the prefix the guest observed: a different response is
never spliced after bytes the guest already saw, and the outcome is retry-exempt. The same
prefix verification applies to the in-session `Range` resume after a transient mid-stream
failure. External peers must deduplicate ambiguous writes. Preview 2 HTTP is not supported;
Rust uses `golem_rust::http`.
Tests: `tests/http/concurrent_recovery.rs`.

**Guest request writes have their own observation boundary.** In primary Agent Stores outside observational owners, `request.new` prepares contents and trailers recorders (`p3/http/request_write.rs`). `client.send` installs their interceptors synchronously, contents then trailers, before its first await or native body construction. A write already pending at installation reserves its identity there; later writes reserve at synchronous native issue, never at first poll. Each identified write takes a distinct ordinal in the guest import order under the invocation anchor and prevents earlier imports from reserving lazily after it. Writes inside a custom invocation body or observational owner, during snapshotting or outside an invocation remain unidentified. A request handle whose send or writes cross a completed custom invocation boundary is unsupported: replay skips that body's guest state. Pre-send consume-body and request drop discard uninstalled interceptors, preserving guest-to-guest reads and cancellation. Host-produced contents bypass both interceptors because recovering a native HTTP body can close its trailers reader. `HostStreamFrame` records transmitted data, not the guest's accepted count. Each write's Start records its identity, sequence, offered count and accepted Completed/Dropped/Cancelled outcome; its End is empty. Replay forwards exactly the recorded prefix and delivers the acknowledgement at the recorded completion boundary. Entity Stores, observational owners and requests with host-produced contents retain native acknowledgement behavior, including for guest-written trailers; their existing live/replay acknowledgement divergence remains a limitation.

Native acceptance waits before Start, parked without a live-call permit: a later guest action can be needed to make the consumer accept. Start and End then append as active work. Repair of an incomplete Start takes the accepted outcome from Start rather than waiting for native acceptance again. An observation claim waits for cursor progress when other guest calls precede its Start; an unaccepted observation may remain absent through the replay tail. A different function or parent with the same identity is indexed divergence, including a new contents write at the ordinal of recorded trailers. Sequence and offered-count mismatches retain the write Start's index. A genuinely absent write whose guest now awaits it before reaching later ordinals can still wait; identities do not prove global quiescence. Ordinary host-call claims remain strict. A pending canonical guest write keeps its invocation alive, so this claim does not park across invocation finishes. The Wasmtime placeholder consumer preserves canonical queued cancellation and EOF when the guest drops an unwritten stream before installation.

Each write takes its ordinal from the issuing invocation's `ImportOrdinals` and captures that invocation's attribution and tail-work tracker at the same synchronous issue boundary. The recorder creates the write's activity only when it receives the write at the first poll, so an issued write that the consumer has not polled holds neither settlement nor idle. Its recorder runs under that capture, not the invocation that created the request. A request retained across agent invocations therefore records and settles each write for the invocation that issues it. A deferred observation whose Start was reverted waits for the natural replay tail before recording a new outcome; deleted history does not release it ahead of surviving history.

Request construction and `consume-body` classify their transmission pipes as relays, as response construction and consumption do: they wait for guest action and cannot keep the owner busy. These scopes end before send, but a pipe keeps its relay classification after send. A guest that needs upload completion must await the transmission result. If the server responds early and the guest never demands that result, the remaining upload does not hold the owner's idle: the invocation can settle and the next invocation can start while it continues. A live transmission relay still vetoes automatic suspension. Relay classification makes no completion guarantee for an undemanded upload across Store loss.

The outgoing request's `body-transmission` result is also a guest input. Its Store task uses
deferred completion and the transmission `FutureReader` retains the delivery token until its
terminal observer confirms consumption or discard. Live and replay both use the fresh-block
delivery gate; replay waits for the recorded marker before resolving the future. A reader retained
across invocations records its marker in the invocation that consumes it. While an invocation
boundary (a terminal, an `AgentInvocationSettled` or an `AgentInvocationStarted`) lies between
the cursor and that marker, the marker wait parks its passive progress wait, so the invocation
that recorded the `End` can settle and the consuming invocation can replay. Its cursor operations
stay active. The wait finds that boundary in `invocation_boundaries`, which the recovery metadata
scan builds and keeps in step with the replay target, so the wait adds no oplog reads. Completing
the host channel without this boundary can wake the POST continuation early and exchange the
import ordinals of concurrent response-body consumers. Response trailers share the same
`HttpFutureDelivery` observer state. Transmission readers returned by request and response
constructors retain weak identity witnesses in the resident `HttpTransmissionRegistry`.
Passing one back to either `consume-body` changes its destination to a host consumer before
Wasmtime pipes it. Host consumption has no guest terminal observer: its markerless recorded
result settles immediately on replay, without waiting for the recipient's later history.
Transfer notification also interrupts an already pending guest-delivery wait. Actual recorded
guest delivery or discard markers cannot be bypassed by transfer.

A request or constructed response consumed with host-created input records its recipient
transmission after demand and input resolution; guest-written input and resource drop retain
deterministic passthrough. The recipient parks on its input before opening a durable call.
Its source may still be an unconsumed resource retained by the guest, even after the recipient
is consumed. Cancelling and dropping or retaining the recipient reader must not prevent the
invocation from finishing so a later invocation can release that source. An underlying outgoing
transmission keeps its own network I/O active; the recipient does not duplicate that ownership.
The live wait of a sent request's transmission ends on entity cancellation: a tool body can hold
the request body open, so the result may arrive only after the body's Store unwinds. The
transmission `Start` then stays incomplete under the body's `Cancelled`, like an open receive.
Both constructors keep pending wiring in the resident registry until the resource
is consumed or dropped. Polling and cancelling a response's transmission read cannot start
active tail work while the unconsumed response remains guest-owned, even when the reader also
survives into a later invocation. The consume boundary captures the current custom invocation's
observational owner before spawning; spawned Store tasks do not inherit the guest-task context.
Transfers can chain: each host-consumed source settles internally and the final guest-facing
recipient owns the observation marker. An incoming client response has no constructor
transmission future; its existing body/trailers path owns any guest observation. The shared
recorder uses the `request::body-transmission` call contract for constructor transmission
results. The executor invokes Golem exports, not a WASI HTTP handler. A future handler-to-network
entry point must activate pending response wiring at its ownership-transfer boundary, like
the existing request-send path, rather than starting recording in the constructor.

Host completion time and guest observation time are different facts. Only the second is a guest
input, and only the second must recur exactly; the first may vary between runs.

Fork and revert retain the exact inclusive prefix. A cut between `Start` and its terminal uses
ordinary incomplete-call recovery; a cut between an accessor `End` and its delivery/discard
marker uses `AtReplayTail`. No outcome beyond the cut is inherited. Revert leaves deleted entries
physically present, so completion-marker discovery excludes deleted regions before checking
uniqueness. A replacement marker for a retained `End` then survives the next reconstruction;
two visible markers for one `Start` remain corruption. Remote-transaction
outcome cuts are still rejected. Test: `reverted_completion_marker_can_be_replaced_and_reconstructed`.

### Quota reserve publication and reconstruction

`golem:quota/types.reserve` is an async accessor import (`durable_host/quota/mod.rs`). Its capacity wait holds neither Store access nor the token terminal gate, so a sibling task or invocation can refund an existing reservation on the same token. A pending SDK borrow prevents destructive transfer, not receiver-side split or merge. Publication takes the terminal gate and debits current credit, not the credit snapshot captured before the wait.

`reservation.commit` is also an async accessor import. It consumes the reservation and retains its token while preparing a `QuotaSettlement`. Preparation changes no shared refund or debt; publication applies it only after the End storage acknowledgement. Before terminal acceptance, cancellation abandons the settlement. After acceptance, the coordinator owns accounting even if the guest discards the result. Raw reservation drop leaves the full reservation charged and only deletes the resident handle.

Reserve and commit drain and capture terminal context through `prepare_effect_completion` before acquiring the token gate. `complete_prepared_effect` must not use the Store until publication or abandonment releases the gate. A synchronous split or merge can hold the Store while waiting for that same gate; reacquiring the Store before publication would deadlock. Scope finishing and guest delivery happen after the coordinator receipt.

The allocator's `QuotaGrant` stays refundable until the owned End coordinator establishes persistence. A failed acknowledgement does not prove absence: quota completion first settles admitted writes, then reads the outer oplog service under the original fingerprint. A matching End publishes the original single-use grant or settlement; definite absence abandons it. A settled ephemeral prefix may end before its unpersisted Start. Missing interior history, identity changes and conflicting terminals are not absence. Reads use the finite indexed-storage retry budget. The call already fails with the persistence error, so only its invocation stops. When the history cannot answer, `TerminalEffectRecovery` forfeits the effect (`ReservePublication::forfeit`, or dropping a commit settlement): the grant stays charged and the token keeps its previous interest, so indeterminate capacity is neither published nor refunded. Tool/custom completion callers do not opt into this quota reconciliation.

Caller cancellation does not cancel an accepted writer: a successfully persisted reservation remains charged even if its result is discarded. `QuotaGrantDelivery` then keeps the funding lease alive until actual Wasmtime consumption, discard or Store teardown; it does not delay renewal, because a published debit may be reported as spent. Construct the reservation resource after accessor delivery admission and before arming the observer; a host-local guard that ends when the host future returns does not protect guest delivery. Token drop deletes its table entry without waiting for publication; the coordinator retains the token state it needs.

Renewal waits only for unpublished accounting (`services/quota/mod.rs`). `UnpublishedGrants` admits each grant and prepared refund to the open cohort; a due renewal cuts that cohort and drains only the cohorts up to the cut, so refunds prepared during the drain do not extend it. The drain ends when they settle or at `renewal_settle_deadline`, halfway to lease expiry; the renewal then reports grants still pending as spent, and a refund that publishes after its lease renewed counts as spent, as with an epoch mismatch. A draining lease admits no grant. A waiter whose amount fits the draining lease stays pending without a capacity deadline and is served once the lease renews; other agents are not blocked past the deadline.

Quota replay applies absolute credit in physical retained End order, including unclaimed terminals and tokens materialized later. Do not apply credit in host-resumption order or infer order from timestamps. Split and merge record operand identities and outcomes. Received tokens use durable observation identities; deterministic successor lineage is only for genuinely unbacked single-consumer local transfers. Backed observations override payload lineage, and a later local successor derives from that immediate materialized identity. Re-observing one persisted result must not alias the resulting tokens. Owners: `durable_host/quota/types.rs`, `replay_state/cursor/commit.rs`, `stream_transport.rs`. Runtime regressions: `tests/non_serial.rs` covers sibling refunds and local-transfer/split-merge reconstruction.

## Replay cursor, claims and strictness

`ReplayCursor` (`replay_state/cursor.rs`) is the single chokepoint: `try_get_oplog_entry` reads
speculatively, `commit_consumed_entry` commits, `move_replay_idx` advances and emits
`ReplayFinished` exactly once. Concurrent accessor host calls may append `Start` entries in
scheduling order that replay does not reproduce, so `claim_start_matching` claims the *first
unclaimed matching* `Start` between cursor and target. A claim with an invocation id is a lookup:
the cursor indexes the recorded `Start`s by invocation id (`start_invocation_ids`, built when the
replay target is set and kept in step with it), and the claim takes the first unclaimed entry
before the next delivery boundary. Only claims without an id scan the oplog. Either way the
lookup routes concurrent completions to the right awaiter. It does not license the guest
to make different calls; when no matching `Start` exists, replay fails with a divergence error
(after any active entity body that owns the cursor head has consumed it; see below).

When no identity matches but an unclaimed `Start` has the same invocation id, its position
bounds the delivery wait. A delivery before that conflicting `Start` must still happen first;
a later delivery cannot postpone the mismatch, since the changed guest may never reach it.
If a sibling already drained that Start into retained history, reject the mismatch before
waiting at the cursor's next delivery boundary: retained calls precede that boundary.
This lets incompatible automatic updates fail instead of parking behind their own old history.
When no `Start` has the invocation id at all, the next terminal of the claiming invocation
(its `AgentInvocationFinished` or local `AgentInvocationFailed`, from the invocation boundaries)
bounds the wait while the invocation's export has not returned: every delivery before that
terminal still comes first, whichever invocation it belongs to, but a delivery after the
terminal cannot postpone the divergence, because the cursor reaches it only after the guest call
returns. A snapshot whose load makes the next
invocation call something it did not call live therefore fails and falls back instead of
hanging.

**Invocation ids.** Scan-ahead alone cannot tell apart concurrent calls with the same function:
their host tasks reach the claim in an order that depends on host scheduling (a replayed 600 s
watchdog `wait-for` could take the record of a completed 300 ms `wait-for` and fire at once). So
every `Start` carries the invocation id of the guest call that recorded it
(`Start.invocation_id`), and a claim (`StartClaim`, `replay_state/claims.rs`) requires the id, the
function name and the kind (call or scope). Request payloads and scope names do not identify
calls. The id (`DurableInvocationId`) is an anchor and an ordinal: the anchor is the oplog index of
the current agent invocation (`AgentInvocationStarted`), entity invocation (`Start`) or parent
custom durable invocation (`Start`), and the ordinal counts the calls numbered under that anchor.
Root custom durable invocations share the counter with ordinary calls.

An import can emit several differently shaped `Start`s with the same id. The mismatch
inference relies on producer ordering, not id uniqueness: a later stage must not attempt its
claim while an earlier differently shaped stage with that id is still unclaimed. Clock
`wait-for` claims before its internal `now`; HTTP send claims before spawning transmission
observation; body consumption claims its parent before its sequential chunks; transaction
admission precedes its scope; tool result observation precedes sequential secret-hold admissions.
`InvocationIdSource::Reserved` does not enforce this ordering: copying an id into independent
concurrent tasks requires revisiting the mismatch inference, especially for a crash prefix
containing only one sibling. A matching Start ahead still takes precedence over a differently
shaped same-id sibling, and remains gated by earlier guest deliveries.

**Custom execution scopes.** Attribution follows the context installed on the current guest
task, not the lifetime of a live custom resource. `begin_custom_durable_invocation` installs a
scope. The synchronous `exchange_custom_invocation_context` captures without changing it for
`None`, or consumes and installs a snapshot for `Some`, returning the actual previous context.
An empty snapshot clears attribution. Snapshots are resident-only, journal nothing, and do not
keep scopes alive. Before installation the host validates the invocation anchor and every scope
registration and live resource; a stale ancestor invalidates the whole snapshot.

Rust `Durability::new` prepares the request; async runners observe and begin on first poll.
Their wrapper saves the outgoing context and restores the dynamic caller after each poll and
after destruction. Body futures, including completed-body resources, are destroyed before
finish; cancellation destroys descendants before the enclosing live resource and writes no End.
Closing a resource absent from the current stack is normal and leaves that stack unchanged.
Finish validates active children and response decoding before removing the resource or scope.
Nested work must complete or be dropped before its parent finishes. Detached work does not
automatically acquire the scope. Go propagates scopes per goroutine through a runtime hook (see
Go custom operations above). The other SDKs have synchronized bindings but do not yet propagate
custom scopes across concurrent continuations; do not infer a cross-SDK concurrency fix.
The synchronous exchange binding (`store | trappable`, not async) is essential: an async import
would capture host-task context too early for the per-poll switch.

- A guest import reserves its id (`GuestImportNumbering::reserve_import_identity`,
  `durability/invocation_id`) at its first durable call, while it is still the guest's newest
  import; a later reservation is refused. The Store's call hook (`CallHook::CallingHost`) decides
  the anchor from the calling guest task's custom invocation scope, and the runtime observer
  (`RuntimeStore::observe`, `worker/suspension`) registers the import, both inside the guest's
  call. Wasmtime reports every import, including polls and custom-context exchanges whose count
  depends on scheduling, so only reserving imports take an ordinal. A host function that `await`s
  before its first durable call reserves at entry (`reserve_invocation_id_before_await`). All
  durable calls of one import share its id. Imports inside a custom invocation body are numbered
  under that invocation's `Start`, so they do not shift the ordinals of their root siblings. A new
  root restarts the ordinals.
- A task that an import spawns is not a guest import: it must receive the id explicitly
  (`InvocationIdSource::Reserved`). A durable call from an unidentified activity fails. Host
  tasks that no guest import issued, such as a tool call a client started, record no id
  (`InvocationIdSource::HostTask`).
- A direct (Store-holding) call takes the identity of the running import
  (`direct_call_invocation_id`, `entity_context.rs`). Store-holding host code that runs between
  guest calls takes the next ordinal under the root.
- A call recorded inside an open durable scope records the id of the call that opened the scope,
  and a host-internal child records the id of its owner. Span-only resource cleanup is a hint
  referencing its opening Start, not another call carrying an invocation id.
- A tool invocation records the id of the guest import that dispatched it, on both the accepted
  entity invocation `Start` and the rejection `Start`.
- Calls observed by a custom invocation, calls while snapshotting, and calls outside an
  invocation record no id. Replay never claims observed calls; calls without an id are claimed in
  oplog order.
- A call of an invocation whose execution-state entry closed, such as a guest task that resumes
  after its invocation settled, still belongs to that invocation (spec Rule 8): it continues the
  closed invocation's anchor and ordinals (`Invocations::closed_numbering`, used by
  `DurableWorkerCtx::numbering_root`), kept until the invocation's task groups exit. Every
  identity replay must reproduce takes this anchor: import and direct-call ids, the positional
  read of a retry-policy change, a root custom durable invocation and the owner of its scope
  (`Invocations::owner_key`), native HTTP request-body writes and guest stream reads.
  `Invocations::key` would read the entry of the invocation the loop runs at that call, which
  depends on scheduling: a live run that numbered the call under that invocation made replay count
  it as that invocation's own work and close it as abandoned.

**Entry ownership.** A reader that drives the cursor without owning the entry at its head — a
positional marker read, a direct call awaiting its own `End`, a sibling's terminal drain — is
entitled to nothing it did not record. Kind and owner are validated before consumption:

- A durable-call `Start` nobody has claimed is never handed to a positional reader and is never
  parked on either: its owner may be a concurrent host task that needs the very Store the parked
  reader holds (an entity body waiting for admission, an accessor task behind a Store-holding
  direct call). The cursor commits past it and **retains** it (`ReplayStart::Retained` in `CursorState::starts`,
  in oplog order, together with its terminal once reached). The owner's later identity claim
  checks retained `Start`s before the head (`claim_retained_start` in `claim_start_matching`); a
  `CompletionDelivered` marker at the head may belong to a
  retained `Start`, so retained-first ordering is required, not an optimisation.
- `ReplayStarts` (`replay_state/starts.rs`) owns each active Start's state under the cursor lock. A `Claimed` entry separates `AheadOfCursor`/`Consumed` position from `Waiting`/`Prefetched` terminal ownership. A prefetched result can reach the host before the cursor consumes either the Start or its exact terminal; it does not authorize guest delivery. `UnregisteredAhead` preserves the Start-consumption obligation before successful registration, after registration failure, or after explicit unregistration. Dropping a receiver retains its terminal sender; explicit unregistration removes a waiting sender but keeps an ahead Start, and leaves prefetched-terminal drainage intact. The derived retained-key index visits retained entries only, not every active claim. Subtree ancestry, fork effects, guest-delivery tokens and reconstruction guards remain separate owners.
- Registration performs fallible terminal lookahead before creating its sender. Failure leaves an ahead Start owed, a head Start consumed, and an adopted retained Start removed with its position/events already published. Do not rewind these effects or treat caller cancellation as registration failure: accepted `run_owned_cursor_op` work survives cancellation. Bulk incomplete resolution belongs to explicit prefix finalization (`CursorTx::switch_to_live`), which retains unclaimed Starts. Merely observing the replay target does not clear claims; the final-terminal path rechecks its receiver under the cursor lock before declaring it incomplete. Registry membership alone cannot replace the distinct claimed-ahead, terminal-ownership, active-awaiter and reconstruction predicates.
- A delivery barrier blocks physical advancement, not adoption of already-retained history.
  `with_claim_tx_admission` first polls one gate waiter, then uses the restricted `RetainedClaims`
  capability under the state mutex while that gate is unavailable. Using retained history means
  claiming a `Start` the reader has already passed, registering its resolver, and publishing its
  claimed position in `last_replayed_non_hint_index`. It does not move the physical reader.
  Advancing the reader means reading and committing the next entries through a gate-owning
  `CursorTx`. On a retained miss the claim keeps the same waiter and rechecks retained state on
  progress; only a gated transaction may classify absence.
  This preserves the cleanup fence's queue ordering.
  Resolution likewise prefers a ready gate and completes the ordinary drain, but can return an
  already-routed host result when the gate remains held. Host readiness is not guest delivery:
  the actual observer still waits for its exact marker. The marker-consuming owned operation
  constructs the `ReplayDeliveryBarrier` before returning, so discarding its unobserved result
  latches failure and releases the gate rather than silently acknowledging delivery.
  The owned resolution task also keeps its receiver and `HistoricalReconstruction` guard when
  the caller cancels. The guard cannot settle reconstruction while a surviving transaction still
  uses it. Cancellation does not authorize generation replacement: the surviving operation must
  finish and reconstruction fences must settle. A cursor-operation fence alone does not prove
  reconstruction has settled.
- Retaining is not consuming. Retained `Start`s and their attached terminals are committed
  through `commit_retained_entry`, which does not advance `last_replayed_non_hint_index`; the
  position is published by `publish_claimed_position` only when the owner claims the `Start`.
  A durable call that derives its position from that index (`begin_function` without a scope:
  the retry point) therefore observes the same value the live run
  saw as the oplog tip before its own `Start` was appended, not a position advanced by entries
  no caller has consumed. The same holds for replay events: a `CardDerived` or `CardInstalled`
  hint trailing a retained `Start` or its terminal is a side effect of that call, and its owner
  looks it up when it replays the terminal (`pending_card_derivation`). Publishing it while the
  `Start` is merely retained would let an intervening authority boundary apply it first, so
  events recorded during a retained commit are deferred on the `RetainedStart`
  (`deferred_events`) and published by `publish_deferred_events` when the `Start` leaves the
  retained map: claimed, adopted into a custom subtree, folded into the abandoned tolerance, or
  released at the live invocation end (`release_retained_starts_at_live_invocation_end`).
- Recovery repairs an eligible incomplete call at its own `Start`, retaining neighboring
  completed calls. It does not discard a suffix to restart a group of guest effects.
- Positional reads through the shared cursor are attributed per Store (`get_oplog_entry(scope)`,
  `OplogEntry::entity_attribution()`): the primary agent consumes only entries with no entity
  parent, an entity body only entries recorded under its own invocation `Start`. A read that
  finds another Store's entry at the head parks only while that Store can still consume it (the
  primary while the cursor replays; an entity body while `body_can_still_consume` holds for
  it). Otherwise `check_parked_positional_read` reports the head as divergence
  instead of hanging replay; the invocation-boundary reader never parks on another Store.
- A `Start` claim that finds no match decides the missing `Start` only when no active entity
  body encloses the entry at the cursor head. A tool call claims its entity `Start` inline, but
  the cursor drains the body's first entries only when the spawned supervisor is first polled. A
  clock call of the guest that claims in that gap stops at the body's unclaimed `Start`.
  `head_owner` (`cursor.rs`) names the owner of the head entry and is shared with
  `check_parked_positional_read`: the parent of a nested `Start`, or the entity attribution of
  any other entry. `nearest_active_body` (a pure function) resolves the nearest active body that
  encloses the head, and the one that encloses the claim's parent: it walks parents and stops at
  the first active body, so a scope of a nested entity resolves to that entity even after the
  outer body settled. The parents come from state the cursor already holds: each resolver
  awaiter records the `parent_start_index` of its claimed `Start` at registration, and retained
  `Start`s keep their entries. The missing-claim path reads no oplog entry; a custom invocation
  claim takes the head from its own exact-id scan. The pure rule
  `missing_start_waits_for` then decides: the claim waits for the head's body, unless that body
  issued the claim or the claim's parent was appended live. A call of an entity nested inside
  the head's body still waits, because that entity is another Store.
  A waiting claim is `Blocked(BlockedOn::ActiveBody)` and runs again on cursor progress or a
  change of the active-body set. The rule applies to ordinary, request-matching, scope and custom
  invocation claims. A body that settles without consuming the head and a claim issued by the
  body that encloses the head stay strict divergence at once. The path where a claim finds its
  `Start` does not change.
- An ordinary claim that still finds no match (`CursorTx::decide_missing_start`) is a reader
  that must make progress. A crash prefix can hold the `Start` of one concurrent guest call and
  not the `Start` of its sibling, because ids are reserved in guest call order but `Start`s are
  appended in host scheduling order, so the sibling's unclaimed `Start` at the head is not
  divergence. The claim treats each record at the head as its owner would once it claimed its
  own records (`sibling_record_at_head`), so the verdict does not depend on how far the sibling
  got: it retains a top-level `Start` with an invocation id, a `Start` under a retained or
  claimed `Start` with the same invocation id (the call of a scope, the child of a host call, a
  tool invocation of the dispatching import), and a record in the subtree of a retained custom
  invocation (adopted when that invocation is claimed). It waits at a record of the body of a retained
  entity invocation, as at an active body's entry or a delivery boundary. It then decides
  against the entry the cursor stops at: the replay target is `ReplayEnded`, and anything else
  (including the call of a settled body, or a foreign id under an ordinary call) is
  divergence. An unclaimed `Start` with the claim's own invocation id was recorded by the
  claiming guest call itself and is divergence before the cursor moves. This identity check
  also precedes `ReplayEnded` and `StoreAlreadyLive`: cursor exhaustion can leave unclaimed
  retained calls, and neither exhaustion nor Store liveness permits replacing their function,
  type, parent, or observational owner. Tests:
  `replay_state/tests.rs::retained_invocation_identity_is_checked_before_live_continuation`,
  `replay_state/tests.rs::missing_start_claim_*`,
  `tests/websocket.rs::websocket_report_loss_recovers_a_crash_prefix_with_one_sibling_start`.
- RPC connection reconstruction also validates the requested remote agent against the recorded
  constructor request before restoring its span or resource. Matching a call's invocation id
  and function does not authorize a different RPC target. The snapshot negative controls in
  `tests/rpc/gc_timed_cleanup.rs` require rejection and full replay without duplicate effects.
- **Owners come from recorded fields only** (`replay_state/owners.rs`, `OwnerMap`). Every
  committed `Start` gets a `RecordOwner` (an invocation, or `AgentLevel`, plus its nearest
  enclosing entity `Start`) from one function of its fields and of earlier entries: the anchor of
  its invocation id, resolved through entity and custom `Start`s to an invocation, which may
  already have closed; else its `parent_start_index` or `observational_owner`; else `AgentLevel`.
  A reference to no earlier committed entry (a forward, deleted or beyond-target index) is an
  `Orphan`, a divergence wherever it is classified and whenever a `Start` whose owner resolves
  through it is committed; no producer records a forward reference, and
  a debug assertion in the primary writer (`primary/state.rs` `push`) checks it. One rule covers a
  parent or observational owner that resolves to no owner: it counts as pruned only when it is a
  committed `Start` whose owner a close dropped; any other entry, such as the creation entry or an
  `End` or hint inside a closed invocation, is an orphan. The map keeps no record of the owners a
  close drops, so the cursor answers that question from the recorded prefix
  (`OwnerMap::unresolved_reference`, `CursorTx::is_committed_start`): the cursor commits every
  visible entry it passes, so a visible earlier entry that the oplog holds as a `Start` is a
  committed one. The cursor caches the last `Start` it confirmed this way
  (`CursorState::pruned_start`), because a store task resumed after its spawner settled records
  every request-body chunk under the same pruned send. A pruned reference gives way to a resolved
  invocation id, or, when the `Start` records no invocation id, to agent-level work. That
  invocation closed, so every entity body on the reference's chain ended, and the `Start` has no
  enclosing body. A close of another invocation keeps a retained `Start` of a closed invocation,
  and one that agent-level work recorded after the closing invocation started (`Class::Keep`):
  that work holds only idle, so the live end checks it against its own invocation. The map is resident state
  derived from the prefix: each cursor rebuilds it, and `set_replay_target` truncates it. It holds
  the one record of each invocation the cursor started: open from its `AgentInvocationStarted`
  (with the return signal of an invocation that records its result at the export's return) until
  its close, then closed with its closing entry, in any order. Every open/closed question of the
  cursor reads that record. A close drops the owners of the invocation's `Start`s except retained
  ones; once such a `Start` leaves the retained set, a later close or the live invocation end drops
  its owner too unless an entity body encloses it (with a body, the owner still decides whether a
  later `Start` under it follows the body's recorded `Cancelled`). The entity and custom anchors
  stay for the life of the cursor, one per entity or custom invocation, because an invocation id
  or a reference can name them after their invocation closed and their owner and cancellation
  still decide such a `Start`. So the map holds owners only for open invocations, agent-level
  work, retained `Start`s and formerly retained `Start`s under an entity body, plus one record per
  invocation and one anchor per entity or custom invocation. Truncation drops the owners and
  anchors beyond a lowered target; recovery sets the target before replay commits anything, so no
  invocation started or closed beyond it, which a debug assertion checks. The owner of a `Start`
  is validated before a reader commits or retains it (`validate_start_owner`); a `Start` that a
  scan-ahead claim finds is validated when the cursor reaches it. So a divergent `Start` is the
  same divergence on every read. Committing a `Start` whose enclosing entity body's recorded
  `Cancelled` precedes it is a divergence. A `Start` of an invocation that already closed, and a
  root `Start` with no id inside an invocation, are work that outlived its invocation and
  agent-level work: they replay where the live run recorded them. Whether a recorded parent
  resolves (an orphan parent or a parent the map never pruned) only replay detects. A producer
  inside a custom durable invocation, where a direct call records no id,
  records the custom root as `observational_owner` (`resolve_current_observational_owner`), as the
  RDBMS `<scope:transaction>` `Start` does; the fork copy in the target repeats the owner fields
  of the source's fork `Start` (`ForkCallOwner`: parent, invocation id, observer), so an
  entity body that called `fork` claims the copy under its entity `Start`. The parent precedes the
  fork `Start`, so it lies in the copied prefix.
- **One predicate decides whether a body can still consume its records**
  (`body_can_still_consume`): an entity body can while it replays or its `Start` is claimed ahead,
  and while its `Start` is retained and its dispatcher can still run (the nearest enclosing body,
  checked the same way, or the primary Store of the owning invocation while that invocation is
  open and its primary guest tasks have not exited). Positional readers, the close and the live
  end all use it.
- **Closing an invocation classifies each retained `Start`** (`classify`, `Class`): `Keep` when
  another open invocation owns it (it stays retained for that owner), `Wait` when the closing
  invocation owns it and an enclosing body can still consume it (the close parks on
  `BlockedOn::ActiveBody`), `Own` when nothing can claim it anymore. Only `Own` records fold into
  the abandoned-record tolerance (`AbandonedStarts`); nothing folds a retained `Start` that no
  close classified as its own. Any other entry
  at the head when the close reads is a divergence too, unless an active body can still consume
  it. On the settled path (the terminal closes the invocation) a `Wait` is a divergence: the
  invocation-boundary reader never parks on another Store.
- **Every `Start` is retainable**, forks included (`is_retainable_start`): a fork's
  `ForkReplayed` is deferred to its claim. An `Own` fork is never folded or released
  (`reject_unclaimed_replay_effect`): applying a fork the replayed guest never requested is a
  divergence.
- **At the live invocation end** (at its terminal on the settled path, at
  `AgentInvocationSettled` when the result was recorded at the export's return),
  `release_retained_starts_at_live_invocation_end` classifies the retained `Start`s against the
  ending invocation (`CursorState::classify_retained_at_live_end`). The caller passes the ending
  Store's invocation anchor, not the last invocation the cursor consumed, so an invocation that
  ends while a later one overlaps it keeps that one's `Start`s retained. It releases `Own` ones that are closed by a recorded `End`/`Cancelled`, with
  a warning; an unclosed `Own` is a divergence error, so that entry is never appended after an
  open `Start`. `Wait` and `Keep` records stay retained; the invocation closes in the owner map
  once nothing waits. Releasing another owner's `Start` would make its late claim re-execute
  live.
- A settled entity body that leaves a retained `Start` whose nearest body it is did not claim a
  call it recorded: a structural divergence (`ensure_body_claimed_retained_descendants`,
  `entity.rs`, through `retained_record_of_body`). This also holds for a body with a recorded
  `Cancelled`, which is aborted only after it claimed its records (see "Tool invocations").
- While unclaimed retained `Start`s exist, a call arriving after the live transition may still be
  their replayed owner, so durable-call admission uses `durable_call_is_live()` (stricter than
  `is_live()`): such calls claim first and append a fresh `Start` only when replay reports none
  remains (`claim_start_for_store`, which also returns `StoreAlreadyLive` for an incomplete entity
  that continued live locally). The primary runtime treats a cursor that became live between its
  liveness check and the claim as `ReplayEnded`, not divergence. Custom (guest manual) durability
  follows the same per-Store admission: `begin_custom_durable_invocation` claims its `Start` by
  invocation id through `claim_custom_start_for_store` and continues to live with the Store's own `ReplayToLiveRole`
  (`Primary` only for the primary agent runtime), so a completed-replay entity body can neither
  settle the primary fence nor fall through to fresh execution. Positional readers,
  authorization and snapshot decisions keep using `is_live()`.
- Per-call quotas (`check_and_increment_{http,rpc}_call_count`, `record_monthly_{http,rpc}_call`)
  are charged before the call's `Start` is claimed or appended, so a refused call leaves no oplog
  entry. They use `durable_call_is_fresh(QuotaClass)`: `QuotaClass::of_recorded_call` is the
  single mapping from a recorded `HostFunctionName` to the HTTP or RPC quota it is charged
  against, the cursor publishes per-class counts of its unclaimed retained `Start`s
  (`retains_unclaimed_start_charged_to`), and only a call charged to a class that still has a
  retained `Start` — which may be that `Start`'s late owner — is exempt; retained `Start`s of
  other classes (or of none) do not suppress the charge. The charging sites name their class
  (HTTP for P3 HTTP, MCP dispatch and external durable streams; RPC for `golem:rpc` invokes).

Resource quotas are separate from these per-call quotas. `services/quota/mod.rs` checks the local monotonic deadline on each reservation grant, including waiters already queued. Both reply variants carry a duration. The executor counts that duration from the successful RPC attempt's send time. An unused amount can still return to a retained bounded lease with the same epoch. A renewal error at or after the holder deadline can mark that lease lost earlier than under the former grantor deadline, so a later commit can skip the refund.

Tests: `replay_state/tests.rs` (`positional_reader_waits_for_a_retained_entity_start_to_be_claimed`,
`interleaved_positional_markers_are_consumed_only_by_the_recording_store`,
`request_matching_claim_adopts_retained_start_behind_its_own_delivery_marker`,
`retained_start_publishes_the_non_hint_position_only_when_claimed`,
`retained_start_names_are_published_per_call_kind`,
`closed_retained_starts_are_released_at_live_invocation_end`,
`unclosed_retained_starts_are_rejected_at_live_invocation_end`),
`tests/tool_streaming.rs` (
`direct_call_waits_without_blocking_body_admission_*`,
`incomplete_custom_durability_waits_for_overlapping_completed_reconstruction`).

Tolerance machinery (poll-ID stabilisation, response reordering, synthesized readiness, "skip
unmatched entries") hides the first real bug and must not be added. Retaining an unclaimed
`Start` is not tolerance: the entry stays claimable only by its identity-validated owner and is
reported if nobody claims it.

## Replay-to-live

Positional operations (retry-policy entries) use
`get_oplog_entry_or_continue_live` and `prepare_live_continuation_at_replay_tail` in
`durable_host/mod.rs`. The positional read waits out reserved completion-delivery gates and
distinguishes an entry from `ReplayEnded`. A retry-policy entry records the `DurableInvocationId`
of the guest import that made it; replay rejects a recorded change of another guest call
(`retry_api.rs::check_recorded_change`), and the primary Store's reader leaves a change of another
invocation at the head (see "Overlapping invocations"). Continuation is allowed only for the primary agent
at `ReplayEnded` or an incomplete entity;
a `ReplayingCompleted` entity is rejected. The helper returns `None` when already live or after
the guarded transition finishes, and retries replay on `ReplayResumed`. A wrong recorded entry
is still a mismatch. Transaction-protocol reads remain strict.

Three different facts are involved, each with its own owner:

1. **Cursor exhaustion** — `ReplayState::at_replay_tail()` observes that the recorded history
   has been consumed; `has_replay_remaining()` observes the opposite. Neither grants live authority.
2. **Shared primary publication** — `transition_phase` moves Replaying → Settling → Live
   (`replay_state/cursor/settling.rs`). `ReplayState::publish_primary_live(linear_memory)`
   runs `begin_primary_settling`, then `finish_settling_to_live` loops until every
   `HistoricalReconstruction` fence has validated and `CursorTx::finish_primary_settling`
   publishes Live (or reports `ReplayResumed` when new history appeared).
3. **Store liveness** — `StoreReplayState::is_live(primary_live_published)`
   (`durable_host/replay_to_live.rs`): `Primary` reads (2); `CompletedEntityReplay` is always
   false; `IncompleteEntityReplay` reads its shared `EntityContinuation` gate; `LiveEntity`
   is always true. Clones share the incomplete entity's gate. The non-primary path calls
   `exhaust_replay_prefix`, not primary publication, and switches its own linear memory to live.
   An incomplete entity can continue its own invocation scope without waiting for the primary.

`PendingReplayToLive` holds a flat `LiveFinalization` payload: `Primary`, `CompletedEntityReplay`, `IncompleteBody`, `IncompleteTool`, or `AlreadyLiveEntity`. `finish_at` consumes the pending value. It publishes an incomplete body's continuation gate directly; for an incomplete tool it publishes only after attachment memory admission returns `Admitted`. Refusal, cancellation and fencing leave that gate closed. Primary, completed-replay and already-live entity finalization need no local gate publication. Successful finalization activates live usage only inside a guest body.

Completed entity replay can settle an incomplete child through the non-primary path without making the parent Store live. The parent's guest still cannot continue with unrecorded calls.

Tests: `entity_store_liveness_is_scoped_to_its_invocation_mode`,
`pending_replay_to_live_is_fail_closed_until_finished`,
`completed_entity_settlement_keeps_the_store_non_live`,
`replay_state/tests.rs::switch_to_live_wakes_parked_awaiter_as_incomplete`,
`replay_state/tests.rs::primary_publication_requires_completed_reconstruction_validation`,
`tests/tool_streaming/mod.rs::incomplete_custom_durability_waits_for_completed_reconstruction`.

Consequences: a host function must not perform a live effect because "the cursor is at the end";
it must observe `is_live` from the durable context. A markerless `End` is delivered once the
cursor drains (`await_natural_tail_end`) with a live-armed delivery token
(`CompletionDelivery::prepare_delivery`), which makes "crash after End, before delivery" safe
without re-executing.

## Invocation identity

An invocation's owner-qualified identity is `OwnedInvocationId`: the owner agent and an
`InvocationId`, the UUID-backed unique part. The owner-qualified identity prints as
`<agent>.<uuid>` on the server, in guests and in the CLI. The oplog stores only `InvocationId`, in
the `invocation_id` field of `PendingAgentInvocation`, `AgentInvocationStarted`,
`AgentInvocationFinished` and the invocation `Error`. Status (`InvocationResultMembership`),
dedupe and `lookup_invocation_result` use the same value. A caller's idempotency key is only an
input to the ID; the raw key is not stored.

A request carries an `InvocationRequestKey`, and admission finalizes it with
`finalize(agent_id, fingerprint, operation)` once the target's fingerprint is known
(`grpc/invocation_session/admission.rs`, `services/rpc/direct.rs`, `durable_host/rpc/target.rs`,
`durable_host/rpc/schedule/mod.rs`):

| Variant | Source | Unique part |
|---|---|---|
| `External { scope, key }` | a key from a caller with a scope. `IdempotencyScope` is the pair of the original caller (`Pair`), an admin that acts as another account (`AdminImpersonation`), or the token IDs of an anonymous caller (`Tokens`). Entry points build it with `IdempotencyScope::of(caller)` or `AuthCtx::idempotency_scope(caller)`; the HTTP create and call routes use the session caller. The IDs hash `IdempotencyScope::encoded`: a tag byte, then length-prefixed fields | UUIDv5 of (fingerprint, scope, operation, key) |
| `Internal(key)` | a key Golem derived, such as `derive_idempotency_key` of the parent ID and the call's `Start` index | the same, with the fixed scope `internal` |
| `RouteSession { scope, key }` | a Durable Streams session, scoped to the route for every caller | the same, with `route:<scope>` |
| `Unkeyed(uuid)` | no key, or a caller without a scope: an anonymous caller without a token, and the raw HTTP router, the OpenAPI handler and MCP, which pass no scope | the retained random UUID |

A lookup by key carries the scope that the worker service builds from the verified authority of the
request. The executor uses that scope, and a lookup without a scope finds no invocation.

`InvocationRequestKey::external` turns a key from a caller without a scope into `Unkeyed`: such a
key is ignored, never rejected or deduped. The operation is the method name, or
`tool:<tool-name>/<command path>` for an agent-hosted tool. Every field is length-prefixed. The
fingerprint makes an old ID unresolvable on a successor incarnation. An ephemeral owner
has no fingerprint before it exists, so its owner ID comes from `owner_key(operation)`; the CLI
derives the same owner to subscribe to its events. Keep the prepared request key, not the final ID,
when a request is retried or forwarded: every retry finalizes it again against the same target.

A key that is already accepted with a different request is an `IdempotencyConflict` (REST 422):
`worker/ingress.rs::ensure_matching_invocation_payload` compares the stored request with
`AgentInvocationPayload::same_caller_request`, including the attached scope card (`scope_card`). Streaming
sessions compare their stream descriptor instead (`worker/streaming/mod.rs`). The stored request
is read from one entry, never searched for: a pending invocation's `PendingAgentInvocation`, the
running invocation's `AgentInvocationStarted` (`AgentStatusRecord::running`, a `RunningInvocation`),
or the request position kept with every result (`InvocationResultPosition::request`, in the
in-memory membership and in the persisted result index). The status fold sets it to the
`AgentInvocationStarted` entry of a started invocation and to the `PendingAgentInvocation` entry of
one cancelled or denied before it started (`fields.rs::InvocationRequests`). A duplicate check
therefore reads the same number of entries however long the invocation ran.

Terminals name their invocation. Replay rejects an `AgentInvocationFinished` whose ID differs from
the started invocation (`replay_state/cursor/reads.rs::get_oplog_entry_agent_invocation_finished`).
An invocation `Error` is a hint: a background retry task can outlive its invocation, so an `Error`
naming a finished invocation is legal. The status fold attributes it only while that invocation
runs, or for the agent's `PermissionDenied` or `InvalidRequest` rejection of a cancelled pending
invocation (`worker/status/fields.rs`). Rejection commits the cancellation and keyed error as an
atomic pair before publishing failure. Cold result lookup preserves the typed rejection instead
of returning generic cancellation. The durable agent reconstructs its torn-down runtime and
continues with remaining queued work without retrying the rejected key. A `Recovery` error never
names an invocation (`check_well_formed`) and does not use this per-invocation rejection policy.

Guests read their identity and caller through `golem:agent/invocation-context`
(`durable_host/golem/agent_invocation_context.rs`). `invocation-id()` and `caller()` read what the
invocation start recorded, so they are not durable calls. An entity Store answers for its
enclosing invocation (`entity_context.rs::current_invocation_id`). Outside an invocation
(component bootstrap, snapshot save and load) `invocation-id()` is none. Constructors run as invocations and expose their constructor invocation ID. Work that Golem starts itself
gets its caller from `golem_started::GolemStartedWork`: snapshot save and load run with the agent
in both roles, and an oplog processor batch runs with the installing account as original and the
source agent as immediate. A unit test (`only_entry_points_build_an_anonymous_caller`) allows
`Caller::anonymous()` once each in `grpc/invocation.rs`, `services/worker_proxy.rs` and
`worker/invocation.rs`. These callers serve an existing-only card transfer, an invocation status
lookup and a validation placeholder, respectively; none starts a constructor or guest invocation. The export functions take no
`caller` parameter; the guest reads the caller from the host. Agent events (`StdOut`, `StdErr`, `Log`) carry the invocation UUID of the
writing Store, including the constructor invocation ID for constructor output; component bootstrap and snapshot save/load output remain outside an invocation. The raw `Log` oplog entry records the writer as an oplog anchor, as a guest read does (`log_invocation_anchor`): an entity's output has its entity `Start` in `parent_start_index`, and other output of code with an invocation ID has in `invocation` the `AgentInvocationStarted` that its guest calls are numbered under (`numbering_anchor`). Background work of a closed invocation records the closed invocation, its writer, while it keeps the closed invocation's numbering, also when another invocation runs or none runs (`log_invocation_anchor` checks `closed_numbering` before the invocation ID of the entry that the loop focuses). The agent event of the same write carries the invocation ID of that entry, or none. A snapshot hook and agent-level work record no `invocation`, although their entry keeps the start index of the invocation before them. The public `Log` resolves the ID from the anchor (`PublicOplogAttributionResolver::log_invocation_id`): the parents of an entity `Start` lead to the `AgentInvocationStarted` of the agent invocation that called it. Output outside an invocation, and output of snapshot save and load, oplog processing or a manual update, has no ID. The resolution relies on the invariant that oplog retention never cuts an invocation; an anchor below the retained start gives no ID, as an entity parent below it gives the agent attribution. `InvocationStarted`/`InvocationFinished` carry the key's `to_uuid()`.

## Invocation attribution and per-invocation state

The host, never the guest, decides which invocation a host call belongs to
(`durable_host/attribution.rs`). `InvocationKey` is `Invocation(InvocationId)` for an agent or
entity invocation, or `AgentLevel` for work outside any invocation. An entity invocation has its
own `InvocationId` (`EntityInvocationScope::idempotency_key`), and each Store holds only its own
invocations, so one variant covers both. `InvocationAttribution::resolve` reads, in order:

1. **The task group.** The executor enables Wasmtime's `task-group-hook`. Wasmtime starts one task
   group per host-to-guest export call, and every subtask that call creates joins it. The invocation
   loop arms the key right before the export call (`InvocationAttribution::armed`, around every
   bindgen `call_*` in `worker/invocation.rs` and `tool/sidecar.rs`); `handle_start` consumes it in
   the call's first poll, before guest code runs. `handle_enter` and `handle_exit` track the current
   group, and `handle_finish` removes it, because group IDs are reused. So `spawn_local` futures,
   subtasks and work after `task.return` resolve to their export's invocation. Instantiation runs
   under `instantiating(key)`, so the core initializer's groups belong to the loop's key: the entity
   invocation in an entity Store, `AgentLevel` in a fresh primary Store.
2. **Golem's scoped value**, a thread-local tagged with the Store, for host work that runs outside
   any guest thread: loop-owned host scopes of an invocation (`scoped`), store tasks spawned for a
   call (`let captured = ctx.attribution.capture(); captured.run(task)`), and host stream producers
   and consumers after their first poll (`Attributed`, which captures the attribution of the read or
   write on its first poll, on the guest thread). The Store tag keeps an inner Store polled inline
   from inheriting the outer Store's answer.
3. **Nothing**: the call is outside any invocation.

A store task spawned without `capture()` resolves to no invocation and reads the loop's entry
(`Invocations::key`). The guest-task context slot (`GuestTaskContext`) holds custom-durability scopes and
retry policy scopes, never the invocation, so a guest cannot carry attribution between tasks.

Missed paths are logged, never denied: `error!` "A guest host call has no attributed invocation"
(the `CallingHost` call hook, `worker/instance/mod.rs`), "An export call started a task group
without an armed invocation" (the group then resolves to `AgentLevel`), and "An armed export call
did not start a task group" (an armed key not consumed while the call runs). An armed call that
ends in its first poll, such as one Wasmtime refused to enter, ran no guest code and logs `debug!`.

Per-invocation state lives in `InvocationExecutionState` entries of `Invocations`
(`durable_host/execution_state.rs`): start index, invocation ID, caller, invocation context and
current span, read-only strictness, whether the operator authorizes an oplog-processor batch,
retry point, per-invocation call counters, a tail-work count, the guest-trap retry scopes, and the
invocation's `InvocationAuthority`. The `AgentLevel` entry
always exists. An entry is open from `Invocations::begin` to `Invocations::close`, which runs at
the invocation's `AgentInvocationSettled` or at a terminal that settles it
(`close_loop_invocation`); closing folds the entry into the `AgentLevel` entry, which then holds
the state of the invocation that closed last. An entry is *in flight* from the start of its export
call until the call ends (`set_invocation_in_flight`, set by `InFlightInvocation::start` in
`worker/invocation.rs`). `set_current_idempotency_key` calls `Invocations::begin`, which closes
every other open entry that is not in flight (an invocation that ended without a settlement that
closed it), keeps the entries in flight open, and starts the new key from the `AgentLevel` entry
(it copies the entry, but moves
its authority), clears its tail-work count and trap retry scopes, and resets a reached final
outcome; other fields persist until the loop overwrites them. Beginning the loop's key again after
it closed reopens its folded state unchanged. Removing an entity scope begins `AgentLevel` again
(`clear_current_idempotency_key`), which moves the authority back. The loop's key names the
invocation the loop acts on now: before the loop continues an invocation in flight at its
export's return, or ends its call, it focuses that invocation (`focus_invocation`).
`get_current_idempotency_key` returns the key of the entry the running code reads.
`Invocations::key` falls back to the loop's key for unattributed work and work of a closed
invocation; agent-level work reads the agent-level entry, never the entry of the invocation the
loop focuses. Host work that the event loop polls outside any task, such as the consumption
observer of a native stream read, is unattributed: it runs as the invocation the loop runs. `own_mut` gives no entry to
unattributed work or to a replaced invocation, for state only the invocation's own work may write.
The entry also holds the invocation's open replay anchor, the terminal replay consumed at its
export's return, whether it recorded its result at the return, and the ordinals of its guest
import calls (`ImportOrdinals`, which the call hook hands to `GuestImportNumbering` with each
import's numbering). Like the authority, the anchor moves to the new entry at `begin`, because
replay opens it before it begins the invocation; `begin` clears the replayed terminal of a new
entry and gives it its own copy of the ordinals.
Loop-owned writers write the loop's entry explicitly. Custom-durability maps stay Store-level,
keyed by start index and scope ID, and each record names its owner key.

- **Tail work.** Each entry counts the activities of trackers obtained while it was attributed
  (`tail_work_tracker()` returns a tracker `counting_on` the entry's count, `tail_work.rs`). A task
  that parks across a settlement keeps its spawner's attribution and count when it resumes in a
  later invocation. The entry's counter closes when the invocation settles
  (`Invocations::close`): work that starts or resumes on it later is agent-level work. The drain
  settles on the invocation's own count, once its export task group exited, or at idle
  (`TailWorkCounts`, `RuntimeStore::idle_or`); agent-level work and another invocation's work
  never hold it. The serial gate after `Settled` runs the Store until the per-worker total is
  zero and the agent is idle. The tracker's current invocation
  (`set_loop_invocation_start_index`) only tells a parked task that waits for an invocation the
  recorded history did not close (`park_until_invocation`) when one runs.
- **Retry policy scopes.** `golem:api/retry-scope` `retry-policy-scope` opens a named policy for the
  calling task (`golem/retry_scope.rs`). It lives in the task's `GuestTaskContext`, so subtasks
  created while it is open and host calls started while it is open keep it. Policy resolution
  overlays the calling task's scopes on the agent-wide policies; the innermost open scope with a
  given name wins (`retry_policy_mutations`). Opening and dropping a scope records nothing; replay re-runs the
  guest, which opens the same scopes. A guest trap names no task, so its retry decision reads
  `trap_retry_scopes`, written only through the invocation's own entry.
- **Authority.** `InvocationAuthority` holds the scope card, its root cards and handles, its card
  interest and the effective surface with its cache state. Its fields are private. The scope
  transitions (`install_scope`, `clear_scope`, `remove_scope_for_revoked_roots`,
  `reach_final_outcome`) keep the card, its handles and its interest consistent; `invalidate` and
  `synchronize_at` change the cache state. The setters for the surface, its expiry, the root cards
  and an entity Store's interest leave invalidation to the caller. Wallet-wide changes
  (re-derivation, root revocation, `interested_card_ids`, invalidation) loop over every entry.
  Two states are explicit. `ScopeBinding` is `Unscoped`, `Bound(card)` or
  `FinalOutcome { admitted }`: `reach_final_outcome` enters `FinalOutcome` at the export's return
  or when its failure gives up, so `bound_scope_card()` is none and the invocation has the agent's
  authority only. The export call's return signal marks the invocation's `ExportReturned` inside
  `task.return` (the waker of its `StagedCall` oneshot; a dropped sender counts too), and the
  `CallingHost` call hook applies the final outcome before the next host call with Store access,
  and at the end of the export's first phase. The card stays installed, hidden by the final
  outcome, until the drain ends; it leaves with the invocation's entry. Host code reads authority
  through `authority()`, an `AuthorityView` that hides the admitted card from a call made after
  the cut-off and shows it to a call made before (`InvocationAttribution::issued_before_cut_off`:
  the import's mark from the call hook, or the scope of a store task, `CapturedAttribution`).
  Accessor host code that touches the Store after an await goes through `with_import_access`, so
  the decision does not depend on when the await ends. Handle resolution and derivation refuse a
  handle to the hidden card, or to a scope card derived from it (whose `lineage` names the hidden
  card), after the cut-off; cards derived from the agent's own wallet stay usable. Code that must
  see the installed card for every caller, such as replay application of root cards, reads the
  admitted card explicitly. Removing the card keeps the reached final outcome. `install_scope`
  binds a new card; `begin` after a reached final outcome binds the admitted card again, if any,
  and marks the surface stale. `Synchronization` is `Stale { last_generation }` or
  `Synchronized { generation }`; a stale surface keeps the generation it was last synchronized at,
  which a durable call's admission reads. `is_current_at` lets the cached surface authorize only
  when it is synchronized at the published generation, card authority is open and none of its
  cards expired.
- **Card decisions** name the attributed invocation in their request
  (see "Card authorization decisions").

Tests: the unit tests in `attribution.rs`, `execution_state.rs` and `tail_work.rs`;
`tests/invocation_context.rs::{a_spawned_guest_future_reads_its_method_invocation_live_and_after_restart,
background_work_after_the_method_returns_reads_its_invocation_live_and_after_restart}`,
`tests/http.rs::assert_body_recorders_numbered_under_their_invocations` (store tasks),
`tests/in_function_retry/http_request.rs::{a_retry_policy_scope_applies_to_a_future_spawned_inside_it_and_ends_with_it,
a_retry_policy_scope_reopened_by_replay_keeps_retrying_after_a_restart}` and
`tests/scope_cards.rs::card_decisions_survive_reconstruction`.

## Invocation queue and results
`enqueue_worker_invocation_with_effect` (`worker/mod.rs`): dedupe via `lookup_invocation_result`
(anything other than `LookupResult::New` returns without appending), then append
`PendingAgentInvocation` and commit before the caller learns the invocation was accepted. The
invocation loop appends `AgentInvocationStarted`, runs the guest, and
`on_agent_invocation_success` (`durable_host/mod.rs`) appends `AgentInvocationFinished` with the
result and waits for the commit receipt before waiters are notified. Durable agents use
`CommitLevel::Always` (storage first); ephemeral agents use `CommitLevel::Deferred` (ordered writer
handoff, without waiting for storage). Completion does not await the status fold; freshness-sensitive
reads queued on the same state actor wait behind it. Actual traps and constructor errors go through
`on_invocation_failure`; decoded outer method errors take the separate path below.

**Call-tree admission.** `PendingAgentInvocation` and `AgentInvocationStarted` carry the raw
`ancestors` field (`InvocationAncestors`: agent ID → invocation IDs or `AgentWork`), outside the
payload and outside the same-key comparison; the status fold keeps the target's own subset per
pending entry (`ancestors_here`) and the raw `caller_waits` flag of the entry. The append job
decides admission once, live, after the dedupe (`AdmissionPolicy::check_append`): a request whose
tree lists the agent and whose caller does not wait (a trigger, `requires_own_record`) is appended
on every agent and waits for its turn; a serial agent refuses any other request whose tree lists
it with `ReentrantCall`; any agent refuses one whose tree lists an invocation held in an
import (`HeldInvocations`, held by `upsert` while the created agent's constructor runs); an agent that is not serial refuses one only while a listed invocation runs or settles there
(or listed agent work runs, `AgentWorkWindow`) and the request would wait. Other immediate method
and tool requests are refused with `PendingBoundFull` (429, `Retry-After`) when the due pending
invocations reach the bound. The refusal stores nothing, so replay never decides again. Besides
the folded status, the only inputs are the resident `AgentWorkWindow` and `HeldInvocations`. Both
describe the running Store, and a reconstructed Store starts with neither a window nor a hold.
The selection-time guard ends only a pending entry that a caller waits for (`Worker::waited_for`:
the entry's `caller_waits`, or a resident mark of an `await()` on its handle, taken before the
await's own check), so a pending trigger nobody awaits waits for its turn.

Method Pending and Started share the original `AgentMethodInput` payload: Native values with
request-local stream ordinals and foreign handles, or PublicJson. HTTP routes encode Native values
using their deployed compiled input schema before dispatch; public JSON is decoded by the loaded
Store. The Store validates the resulting input against its selected method schema, not a predicted
pending update. Recorded Prepared bindings restore endpoints, not scalar values or argument order.
Same-key matching compares the original request. Public oplog projection needs no method metadata
and redacts Native host capabilities in its typed value. Explicit stream paths distinguish ordinal
placeholders from ordinary integer values; live endpoints are never persisted.

Invocation-driven creation validates the method and original input against the component chosen
in the missing-owner branch, under the existing creation guard and before persisting Create.
This includes public-session fingerprint resolution and local/remote RPC preparation. Invalid fresh
calls leave no incarnation. A waiter whose shared initialization rejected another caller's request
retries with its own request; existing owners skip this creation check and retain selected-execution
validation and recorded-result precedence. Explicit creation remains a separate operation.

A proven lowering rejection before guest entry commits the keyed rejection and settles that
invocation without tearing down a healthy durable runtime. A failed or fenced rejection commit,
guest-entered failure, interruption or infrastructure error keeps its recovery path. Lazy HTTP
appends validate producer headers, body limits, content type, JSON syntax, item count and values
against the deployed element schema before creating a missing session. After readiness, the retained
body is also converted against the session's element schema before append.

Read-only cache observations are a resident exception, not durable admission for each follower.
Establish hits and joins under the existing lifecycle boundary after rechecking the captured
resident revision and cache epoch. An executing miss still validates against the loaded Store.
Share and populate only when its selected revision matches the immutable observation revision,
which also pins the read-only/cache/principal policy. A mismatch or failed owner sends an
unpersisted follower through its own cache-bypassing durable admission; recheck its own key first.
Do not copy an owner's failure or durable identity to a follower. Release lifecycle exclusion
before waiting for admission or completion. Cache hits/followers persist no invocation or alias.
On an agent that is not serial a miss starts like any other invocation, alongside writers. A
writer's changes reach the epoch only when it records its result, and its background work can
change the state after that, so a miss is cached only if it also ran alone: no writer was in
flight at any point while it ran and no background work of a settled invocation was alive at its
start (`read_only_cache/misses.rs`). The Store reports each start from its own state
(`InvocationCall::begin`), live and in replay; only a live result ends the miss's window.

### Cancelled invocations and the invocation listing

`Worker::cancel_invocation` (`worker/lifecycle/mod.rs`) decides under the instance lock and answers
a `CancelInvocationOutcome`: `Withdrawn` (pending or scheduled), `Requested` (started, see below)
or `NotPending` (finished, unknown, background work given up, or an agent that exited or failed for
good: `worker/invocations.rs::runs_no_more`). A withdrawn invocation ends with the typed outcome
`cancelled` (`InvocationResult::Cancelled`, `WorkerExecutorError::InvocationCancelled`,
`InvocationEnd::Withdrawn`), not with a failure. `withdraw_pending_invocation` commits
`CancelPendingInvocation`, then publishes the completion, so callers that wait on the key wake with
`cancelled`. A reused key, invoke-and-await, lookup mode (`InvocationStatus::Cancelled`) and RPC all
answer the same outcome; RPC maps it to the permanent `rpc-error.cancelled`, so a caller never
retries a cancelled callee. A dispatch whose binding matches a reservation that already has a
disposition answers `InvocationCancelled` too: the source dropped that exact call. A generation that
retired refuses to cancel, and external cancels go to the generation that replaces it
(`Worker::cancel_invocation_in_current_generation`).

**Cancel requests of started invocations.** Cancelling a started invocation is cooperative: it
never aborts guest code or a host call in flight.

- *Acceptance.* An invocation that executes, or whose background work runs
  (`RunningInvocation::accepts_cancel_request`, so `Settling` without a give-up too), and the
  pending method of an ephemeral target whose execution began, get
  `InvocationCancelRequested`, a hint that replay does not consume at its position. The decision
  and the append run under the instance lock, so racing requests write one entry and a repeated
  request writes none. The status fold keeps the first request per cancellation scope in
  `AgentStatusRecord::cancel_requests` and drops it at the invocation's `AgentInvocationSettled`, or
  at a result that no settlement follows; a request after that changes nothing.
  `InvocationSummary.cancel_requested` reads it. REST answers `202` while the invocation is not
  terminal and `200` once it is.
- *Tool scopes.* `InvocationCancelScope` pairs the inherited invocation ID with an optional entity parent Start index. Tool handle cancellation commits `GolemToolCancel` and requests that exact command through the state actor; it does not abort the body. Entity requests end with their body terminal, independently of sibling commands or the enclosing invocation. External invocation cancellation also requests active command scopes. `tool-error.cancelled` needs a committed request of its own scope, otherwise it becomes a remote internal error. Native observers and MCP cancellation use durable calls and body-owned cleanup; read `reference/tools.md` for their replay and lifetime rules.
- *Registry.* `worker/cancel_requests.rs` holds the committed requests for every Store of every
  resident generation. A key enters only after its entry is committed, so guest code never sees a
  request the oplog lacks. It is seeded once from the loaded status, so a request that arrives
  while a Store replays is neither lost nor seen twice.
- *Delivery.* Guest code sees a request only through `golem:agent/invocation-context`:
  `is-cancel-requested` (a durable `ReadLocal` read, `GolemAgentIsCancelRequested`) and the
  `cancel-requested` future. The future's producer drives the delivery
  (`durable_host/cancel_delivery.rs`), so the Store polls it. Live, it waits for the committed
  request and a guest block that no import holds, and in one poll consumes that block, reserves
  `InvocationCancelDelivered` and resolves the future, so the guest's reaction follows the marker.
  Replay resolves the future at the recorded marker; a task of the delivery takes the replay
  barrier there, because a dropped driving future would drop it. A cancel hold uses only a block of
  the run that polls it (`DriverState::run_start`). The marker is a delivery boundary like
  `CompletionDelivered`; a marker whose invocation is no longer open is inert. Closing the
  invocation's entry closes the delivery under the lock that reserves the marker, so no marker
  follows the settlement, and a request no guest code waits for records no marker. The delivery is
  passive: it holds back neither settlement nor idle. A pending `cancel-requested` read lets the
  agent suspend, as a promise wait does, and its producer stops the instance when the agent commits
  to suspend (`RuntimeStore::suspended`), because it can be the only wait of the guest. For the same reason the delivery of a request to a
  replaying Store takes that Store live at the replay tail and does not wait for another host call
  to do so. An undelivered request holds back automatic suspension (`CancelDeliveryHold`), from the
  moment the delivery sees it, and resumes a suspended agent; a recovery or a revert that
  finds a request after the `Suspend` entry starts the agent
  (`AgentStatusRecord::has_pending_work_to_recover`).
- *Outcome.* Guest code ends the invocation as cancelled by returning `agent-error.cancelled`. The
  live write (`DurableWorkerCtx::returned_failure`) records `AgentError::Cancelled` only when the registry
  holds a request of the invocation, and `unrequested_cancel_failure` otherwise; replay
  (`ReplayState::agent_method_failure`) accepts either recorded form, because the registry no
  longer holds the key of an ended invocation. A constructor's cancelled failure is decided where
  its result is built. A cancelled failure is never retried; a later give-up leaves it `cancelled`
  (`InvocationEnd::Cancelled`). Code that catches the request and returns a value completes.
- *RPC.* A durable source commits an immutable `AwaitedRpcRecord::Bound` before dispatch escapes. It binds the typed awaited `Start`, exact source and target incarnations, dispatch identity and verified starter principals. A guest drop commits `Cancelled` with its binding pointer through the worker state actor (`worker/state_actor/dropped_rpc.rs`). Registration in the persistent cancellation `RecoveryIndex` precedes that commit. The call retains its original receipt across a torn drain, so settlement waits for the durable intent, not the target reply. Recorded replay terminals and structural teardown arm no new cancellation. Incomplete opening cleanup can continue only at the natural live tail.
- *RPC recovery.* The executor supervisor (`services/worker/cancellation_recovery.rs`) discovers exact source incarnations independently of `RunningWorkers`, guest traffic, Store restoration and source invocation settlement. It loads the retained obligations without starting a Store. Scan and source futures remain independently pollable; an outstanding actor receipt stays in its original future across scans, not in an external-I/O slot or a repeatedly submitted job. External attempts are bounded and failed sources receive capped backoff without a lifetime cap. Shard ownership and the immutable oplog epoch fence old-owner writes. Existing-source registration, fresh reconciliation, acknowledgement and removal use the source actor under the cross-shell recovery guard. Stale-incarnation cleanup uses the same guard and authoritative identity checks; lookup errors preserve membership. Backend retries keep the guard.
- *RPC status.* `AgentStatusRecord::awaited_rpc` holds references, never inputs or outputs. A source keeps the `Bound` index, digest and invocation ID of a call until its terminal, or until the acknowledgement when it was dropped with an intent. A target keeps every reservation: the `Reserved` index, the binding digest, the disposition and the `Observed` index. Only a revert removes reservations, so the status cache writes each one to an `ar:` field of its own, outside the core. `read_binding` and `read_observation` load the full record from the oplog. Terminals and acknowledgements of finished source calls are not in the status; the source actor folds them on demand (`read_awaited_rpc_history`). A revert of a terminal invalidates the fold baseline, and the refold restores the binding reference.
- *RPC history boundaries.* Recovery folds retained protocol facts across snapshot replay skips, hydrates external payloads and respects operator Revert deletions. Revert publication shares the source actor queue with acknowledgements: after taking the recovery guard it rejects a changed preflight tail, registers resurrected obligations before committing, folds the complete batch and removes membership only after a fresh read. Removing only an acknowledgement permits another send; removing the intent stops new sends but cannot retract an already validated relay. A target can be reverted to any point. Its revert batch writes an `AwaitedRpcRecord::CarriedReservation` for each answer to a dropped call that the cut removes, because the source does not cancel an acknowledged call again. When the cut makes the invocation of such a call pending or running again, the batch also cancels it again, also when it had finished before the drop. The batch also carries the undropped reservation of an invocation that stays pending, because a revert keeps unstarted invocations: without the reservation the target would refuse the source's cancel or repeated dispatch as an unrelated invocation. Other undropped reservations and observer receipts go with the cut, as invocation results do. Each dispatch attempt reserves first, and a dispatch that lost its reservation to a revert gets the transient `AwaitedRpcReservationLost`, which proves that the target accepted nothing, so a streaming call is sent again too (`TaskRetry::AdmissionOnly`). A fork rejects every copied typed awaited `Start` without a retained `End` or `Cancelled`, even before binding. Completed preparation children do not finish their awaited parents, and snapshot skips are not deletions. Copied protocol facts become inert `Forked` hints before payload copying; guest `Cancelled` terminals remain but lose their binding pointers. The child adopts neither outbound obligations nor target admission protection.
- *RPC authority and acknowledgement.* Local and remote relays use the same proof validation. The proof names committed retained source evidence, not credentials or asserted target authority. Live shard-manager epoch reads bracket the retained source read. The target serializes cancellation with admission: it commits a same-key fence before admission, withdraws matching pending work, requests cooperative cancellation of running or settling work, or detaches a read-only observer without cancelling its execution owner. When exact acquisition finds no oplog of the bound target incarnation, or another incarnation, the target answers `TargetGone`: no dispatch can reach that incarnation again. A deletion in progress, unreadable storage or uncertain ownership is not an answer, and the intent stays pending. Only a recognized definitive disposition permits an exact durable source `AwaitedRpcRecord::Acknowledged`. Lost replies retain the intent and retry against target deduplication. An existing exact source loses discovery membership only after a fresh guarded retained fold finds no pending intent. Ephemeral sources retain best-effort invocation cancellation; unbound stream cleanup remains separate. A drop by a torn-down caller sends nothing (`TeardownProbe`).
  `invocation-handle.cancel` answers `true` for a withdrawal and for a recorded request.
- *Rust SDK.* `InvocationContext::signal()` returns a `CancelSignal` (sticky `is_requested()`,
  `check()`, `cancelled().await`). A method returning `Err(Cancelled)`, or an `Err(e)` with
  `IsCancelled::is_cancelled(&e)`, ends as `agent-error.cancelled`; the agent macro checks the
  result with an autoref probe (`golem_rust::agentic::CancelProbe`).

Tests: `golem-worker-executor-tests/tests/cancel_idiom.rs`, the cancel rows in `api/mod.rs` and
`rpc/guest_invocation_handles.rs`, and the fold tests in `worker/status/tests.rs`.

Each result position (`InvocationResultPosition`) also records how the invocation ended
(`InvocationEnd`), its operation (the method name or `tool:<tool>/<command path>`, at most
`MAX_INVOCATION_OPERATION_BYTES`), its kind, and when it was accepted and last changed.
`PendingInvocationRef` and `RunningInvocation` carry the same listing data, so listing reads no
payload for them. The fold takes the operation from the one decode it already does; catch-up never
decodes a payload and takes operations the status already knows
(`fields.rs::known_request_operations`). An external payload leaves the operation `None`, and the
listing reads it from the request entry.

The persisted invocation-result index is a cache of the oplog. `remove_cached_status` and a cold
status write clear it in one storage call (`clear_invocation_result_index`); missing metadata reads
as `Incomplete`, never as `New`, so dedupe stays correct, and catch-up rebuilds the index from the
oplog. A field that does not decode resets it.

`InvocationEnd::Retrying` is not a terminal result while the invocation can retry. Result lookup keeps these markers out of `hydrated_invocation_results` and answers known pending markers without reading their error history. The persisted index can advance beyond a caller's status: a retry marker newer than that status is pending too. Invocation listing reports such a newer marker as retrying even if the status still describes a previous failure. Real committed completions newer than the status remain readable from the hydrated cache. Stop cleanup notifies retrying waiters; resuming clears its synthetic cached failure.

`Worker::list_invocations`, `get_invocation` and `lookup_invocations` (`worker/invocations.rs`)
merge the recent results, the persisted index (or, while it is incomplete, a fold of the oplog),
the pending invocations and the running one, and keep the entry with the latest change per key.
They order by (last-change oplog index, ID), newest first: inside one agent the index is the
recorded order of status changes, while displayed timestamps can go backwards across executor
moves. A listing costs O(history). The state comes from the same rules as
`lookup_result_from_cached_result`: `scheduled` until `not_before`, `pending`, `running`, `waiting`
for the running invocation of a suspended agent, `retrying`, `interrupted`, `completed`
(including a declared method error), `failed` and `cancelled`. Lookup derives the invocation ID of
a raw key under the caller's scope for every operation the agent has run, so a key used on a
method that a later revision removed is still found. These reads never start the agent; an
ephemeral agent whose instance is gone is reconstructed for observation, and its older results are
read from the oplog, since it has no persisted index. The executor RPCs `GetInvocation`,
`ListInvocations` and `LookupInvocations` (`grpc/invocations.rs`) expose them; the list cursor is
bound to the agent and its fingerprint.

Full invocation reads use the accepted request index to retrieve the recorded caller, including payloads stored in blob storage. List and lookup responses remain summaries. Unknown request entries produce no caller field. Claims stay hidden unless the reader requests them and can read that request entry. The claims-bearing read names the authorized request index; when the request entry changed in between, it returns no caller and the current index, which the worker service authorizes before it reads again. Summary reads for cancel and lookup skip the request entry. These reads do not start the agent or change its oplog.

The agent lookup mode of an invocation session returns the stored output of a completed
invocation (the method value or the tool result, with the component revision that produced it),
not only its status. A lookup that names neither a method nor a tool accepts either result kind.

### Invocation-local method errors

A valid outer guest `agent-error` from an agent method becomes `InvokeResult::MethodFailed`, not
a trap. `on_agent_method_failure` (`durable_host/invocation.rs`) finishes required cleanup and
appends `AgentInvocationFailed { invocation_id, error, start_index, entity_parent_start_index }`.
It uses the same durable `Always` / ephemeral `Deferred` completion barrier before publishing
the existing `InvocationFailed` response for that key. A failed cleanup or commit retains its
infrastructure failure path and does not publish the method outcome.

Mutations before the error remain. Mutating methods invalidate the read-only cache before
publication. The status fold indexes a completed failure and clears its running key without
setting fatal `last_error_kind`. The durable serial loop keeps the same Store and runs queued
work; it neither retries the method nor fails other keys. Ephemeral owners still archive after
their one accepted method. A persisted local outcome is observable after archival, but a lost
incomplete ephemeral method is never replayed to manufacture a result.

`AgentInvocationFailed` is a positional terminal, not an error hint. Re-execution reconstructs partial state and validates the invocation ID, error payload, invocation anchor and entity parent before consuming the terminal. A success
or actual trap instead of that terminal is divergence. Completed replay neither appends nor
publishes another terminal; cold same-key lookup reads the stored failure without guest execution.
Only an incomplete durable invocation at the natural history tail may settle live.

Declared schema error values stay ordinary results. Constructors, Rust panics, actual Wasm
traps and malformed ABI errors keep their fatal paths. Go normalizes only handler-stage panics;
Scala marks handler throws and failed Futures before encoding; Effect catches escaped handler
failures/defects before codecs and HTTP cleanup, leaving interruption distinct. SDK machinery
failures are not permission to reuse a damaged instance.

The live loop hydrates an ordinary invocation from its committed Pending entry into an
executor-local `HydratedInvocation`. Started reuses that exact payload reference, including its
cached serialized bytes, instead of serializing and uploading the payload again. Lowering uses
a separate invocation clone and cannot replace the retained original payload. This does not
reuse the Pending context or wallet pins: the start hook checks current authority, records the
executing context and current wallet pin, and commits Started with `CommitLevel::Always` before
guest execution. `ManualUpdate` takes its separate snapshot path and does not pass its Pending
payload to this hook. Fork rehomes both references into the target owner; archive and revert do
not individually delete a referenced payload blob.

During replay the recorded result is compared with the recomputed one
(`replay_equivalent`); a mismatch is an `unexpected_oplog_entry` determinism error. Tail work
(`durable_host/tail_work.rs`) keeps the store loop running until no spawned task is still
*active*, so a task's positional `Start`/`End` never lands after the invocation settles (tasks
parked at guest-driven safe park points may span invocations); see "Settlement at the export's
return" below for where that is. Hints can follow `Finished`:
`invocation_loop.rs::agent_invocation_finished` completes the streaming session (protocol
terminals, `StreamSession { Finished }`) after `on_agent_invocation_success`.

This execution-needing path acquires no capacity during preparation; cancellation cannot split its
durably enqueued acceptance prefix. Read-only hits/followers persist no invocation/result/alias.
Test: `tests/api/mod.rs::invoking_with_same_idempotency_key_is_idempotent_after_restart`. After an
executor restart, an old key returns the recorded result without re-running the guest.

P3 HTTP send arms a Store-owned request leak guard before Start admission, not just before
replay resolution. Guest cancellation can drop the send while its claim waits at the cursor gate.
The guard fences owned cursor operations, deletes and drains the request. This releases the
guest's body/trailer writes without re-issuing the request. Both replay consumption and live execution disarm
the guard when they take request ownership (`durable_host/p3/http/{send,replay}.rs`).

P3 HTTP response frames remain explicit parent/child durable calls, not consumer-journal records.
Data and ordinary EOF settle their child delivery tokens at Wasmtime's per-read consumption
observer. Producer readiness is too early: it can reverse a timer/EOF ordering during replay.
The producer exposes at most the guest read's capacity and retains the frame's suffix; the first
positive consumption records the frame's marker, and later suffix reads add no durable child.
A fresh frame demand always parks, while an already buffered suffix is available inline on both
paths. Explicit cancellation acknowledgements keep their producer handoff boundary before
waiting for parent finalization, avoiding an observer/acknowledgement cycle. Trailers still settle
the parent's token at the future's terminal observer. Tests: `tests/http.rs` cancellation and
offline-replay controls, and `tests/tool_streaming/mod.rs` Git partial-download recovery.

### Settlement at the export's return

A successful constructor and agent methods whose declared result contains no stream record their result at the
export's return (`worker/invocation.rs::InFlightInvocation`, `ReturnRecorder`).
The call is split in two. `InFlightInvocation::start` prepares the call (`InvocationCall::begin`:
the primary body, the invocation deadline, read-only strictness, the operator flag, the caller)
and spawns the export as a task of the Store (`spawn_export`), which runs only when the event loop
runs. `InFlightInvocation::continue_at_return` runs the event loop until the guest calls
`task.return` (`wait_alone`); the export's task and its work stay in the Store, so
the drain, a later event-loop run, continues them, and `InvocationCall::end` removes what the
start installed. A busy period of the agent is a series of such runs, with
the result recording, the `Settled` commit and admission done between them. A new invocation
joins a busy period with others in flight only at a guest block: before its
`AgentInvocationStarted` is recorded, the loop runs the Store until the first blocked poll after
the start was decided (`run_until_guest_blocks`, `RuntimeStore::next_guest_block`), and consumes
that block's edge, so a start is one async event per block, like a completion. Replay waits for
the `AgentInvocationStarted` at the cursor's head and then for the next guest block. A run that
stops when a call arrives, or at another invocation's return, is not at a block: guest tasks may
still be ready, and an export started there would join them at a point the oplog does not fix.
A guest that only yields never blocks, so it delays the start. The busy period ends at the
agent's idle: after its settlement, the last invocation in flight waits until the agent is idle
(`InFlightPhase::AwaitingIdle`, `Waited::Idle`), and ends at once when another invocation is in
flight. Without that wait, agent-level work of an agent that is not serial (a background future
woken after its invocation settled) would not run until the next invocation arrived. Between the
runs, the loop runs resident requests that only read the Store
(`QueuedWorkerInvocation::waits_for_idle` is false for all but a guest snapshot); a guest
snapshot and a pending update wait for the busy period's end, and admission stops while an update
waits, so the period ends instead of starving the update. Each run also polls the interrupt
signal first (`Stop::Interrupted`): exports that all wait on in-guest state (a channel, an async
mutex) make no host call that could see the interrupt, so the run itself must stop, and the loop
starts nothing while the interrupt is pending. A run that fails
stops every invocation of the busy period: the step of the invocation whose code trapped
(`InvocationAttribution::trapped`, from the fork's `TaskGroupHook::handle_trap`) takes the
failure, or the oldest one when that is not known; replay picks the same one
(`InvocationAttribution::trapped_among`). Each invocation without a result then shows
`retrying` under the agent's one retry state (the `Error` retries from the oldest invocation's
`AgentInvocationStarted`), and a give-up fails all of them. The export's task
certifies its runtime activity as a root (`RuntimeStore::certify_root`), so suspension and the
deadlock check treat it as the root of the run. Then the invocation deadline is disarmed. Each
invocation arms its own deadline (`InvocationDeadline`, a small `Armed`/`Fired`/`Disarmed` state
machine); the Store counts the fired deadlines whose guards live, so arming or dropping one
invocation's deadline never clears another's, and a fired one stops the agent like a trap.
`AgentInvocationFinished` (or `AgentInvocationFailed`) is appended with `awaits_settlement`,
committed and published. Same-key callers get the result now. Then the invocation's background
work drains: spawned guest tasks, active store tasks and retained durable calls. The drain
(`run_until_settled`) runs the event loop until the invocation's own work ended (no export task of
it, or subtask of one, is left, `InvocationAttribution::has_task_group`, and none of its own store
tasks is active), or until the agent is idle (D8): a blocked poll of the run finds no running
export and no active import, host transfer, queued guest call, worker function or
Store-retaining fiber in the Store, no open activity in another Store of the owner, and no active
tail work (`RuntimeStore::idle_or`). The run checks both at every blocked poll and wakes the drain
only at one that ends it, never at a busy one: a drain woken at every block polls again, which invalidates the
blocked run, and then the suspension policy never suspends a draining agent that waits on a
timer or an RPC. At an idle block the driver polls once more at once, so the drain ends in that
poll, with no scheduler round trip between the result and `Settled`. The end of work outside the
Store (an outside wait, an external or delegated activity, an activity in another Store) does not
poll the run, so it wakes a draining run to check again, as it does for the deadlock check
(`outside_recheck`). A guest task that is still alive then waits only
on in-guest state, such as a waiter nothing wakes: it keeps its task group, so the invocation
settles at idle and the task stays parked in the Store. Before D8 such a drain trapped with
`AsyncDeadlock`. Agent-level work, and work of an earlier invocation that this one wakes, keep
their own attribution and never hold this invocation's `Settled`: they hold only idle. The serial
gate (`run_until_idle`) runs the Store until the agent is idle after `Settled` and before the next
`AgentInvocationStarted`, so their entries lie before the next start, and replay runs them there
too. A trap in that run fails the agent without replacing the settled result. A
Store without a runtime observer drains every guest task (`SettlementDeadline::AfterResult`). Tool children
settle before the result is recorded (`settle_tool_children_before_result`), and their failure
fails the invocation; tool children that the drain starts settle at its end (`end_tool_parent`),
before `AgentInvocationSettled`. Neither
`max_invocation_duration` nor `tail_work_settle_timeout` bounds the drain. Its end appends the hint
`AgentInvocationSettled { invocation_id, consumed_fuel }` (`on_agent_invocation_settled`); after
the serial gate the loop starts the next invocation. The admission policy picks it
(`invocation_loop/admission.rs`): the first due pending invocation in arrival order decides, and
while it waits no later one starts. A non-serial agent starts it while fewer than
`limits.max_running_invocations_per_agent` run; a serial agent, and a manual update on any agent,
only while the agent is idle. The constructor run holds the admission gate on every agent,
serial or not: nothing starts while it has no result, and after its result its background work
follows the ordinary rules (a constructor error is recorded after its background work, so that
work holds the gate too). A snapshot load holds the gate as well, without a rule in the policy:
it runs while the instance is prepared, on recovery or for a snapshot-based manual update, before
the loop selects any work. The serial loop selects only between invocations, so it always
finds the agent idle. Monthly caps are checked when the selected invocation starts. When a live invocation of a durable agent
ends its drain and the loop's next work is a due queued invocation, the hint stays in the oplog
buffer and the `AgentInvocationStarted` commit of that invocation stores both, with one status
fold that covers both in order (`Worker::defer_settlement_commit`). Until then the status shows
the invocation settling, as during any `Settled` commit. The loop commits a deferred `Settled`
on its own before other work (a resident invocation, an idle turn, a pending update, or a
pending invocation that writes no `AgentInvocationStarted`), before it waits for a command or
for a concurrent-agent permit that is not free at once, and when it exits
(`commit_deferred_settlement`); a failure of the next invocation before its start commits it in
`on_invocation_failure` before it reads the retry state. The start of the next invocation
(payload hydration, scope card, card-event boundary, instance lock) runs with `Settled` buffered
and the status `Running`, so an interrupt or resume decision made in that step sees a running
agent. `Settled` is committed on its own when nothing is queued, for ephemeral agents (at
`Deferred`), and at the replay tail. A crash before the next start loses at most the buffered
`Settled`: replay reaches the replay tail with the anchor open and settles it live. Only the
constructor and agent methods whose declared result contains no stream can record at the return
(`records_result_at_return`): methods whose declared result contains a stream, snapshot save and load
(including a manual update's), oplog-processor batches and, on a serial agent, external-tool
invocations keep the settled path: their work settles before their terminal, and they write no
`AgentInvocationSettled`. A serial agent that takes images while its invocations run is the
exception for methods that use streams: they run in a busy period of their own with the waits of the
settled path. `wait_alone` stops for an image while the guest writes
(`run_until_guest_tasks_exited`), and `settle_stream_producers`, which the settled path runs too,
then drives what is left. They write the same entries, so a history replays with the setting on and
off. For the same reason both keep the authority of the invocation until its producers ended, and
not only until the return. A start restores an image in flight also with the setting off. Replay
then runs the invocation of the image in a busy period, which alone continues every kind of it, and
hands it over at the tail as usual. The agent takes no more images in flight, and its next
invocation starts on the settled path after the end of that one. On an agent that is not serial,
methods that use streams and
external-tool invocations do not take the settled path, which runs the whole Store until every
guest task exited: they run in the busy period, under the running bound. An external-tool
invocation's task runs the tool's body under the invocation's own attribution (not an armed
export call: host code starts no task group); after the body returned it waits in
`InFlightPhase::Draining` for its own work, ends its tool parent (`AfterOwnWork::EndToolParent`)
and records its terminal, read in replay with `TerminalRead::AfterOwnWork`. Snapshot save and
load and oplog-processor batches still run alone: admission waits for the end of the busy period
before them (`AgentStart::WaitsForIdle`). After the export's return, `InFlightPhase::Draining`
waits until the invocation's own work ended (its export task group, which holds the guest tasks
that produce its streams, and its own store tasks) or the agent is idle; an agent error waits
there first, so the producers of streams in the error run before it is mapped.
`InFlightPhase::Materializing` then materializes the result in the invocation's streaming session
as a task of the Store, and a result with streams produces again before `settle_after_own_work`
settles the invocation's own schema producers and checks its schema outputs. The producers and
output tasks are per invocation (`InvocationStreams` in `InvocationExecutionState`), so one
invocation's settlement never settles a sibling's. A trap stops every invocation in flight, so it
settles the producers of each of them as trapped, and the producers that agent-level work
registered settle with the next settlement of an
invocation (`Invocations::settle_producers`). In replay the terminal is read at that point
(`ReplayState::get_oplog_entry_agent_invocation_terminal_in_open_anchor` with
`TerminalRead::AfterOwnWork`), which waits while the head belongs to another open invocation. That
wait for the invocation's own work is bounded by the agent's idle, not by
`tail_work_settle_timeout`; a serial agent keeps that bound once every guest task exited, on the
settled path and in its busy period. Of a constructor, only a success is recorded at the return. On a
constructor error, `dispatch_call` first drains the background work through
`run_guest_call_settled`, within the invocation deadline and `tail_work_settle_timeout`; the error
then takes the constructor's fatal path (`unrecorded_at_return`) with no `awaits_settlement`
terminal.

Stream inputs alone do not delay the terminal. Input reads after the return are background work. An input still open when the drain ends, including a reader held in agent state with no read in flight, ends consumer-cancelled before `AgentInvocationSettled`. Session completion waits for every input terminal, including forwarded inputs.

For a declared stream result, `AgentInvocationReturned` stores the whole value and stream bindings in the same batch as its `StreamRegistered` entries. Classification uses the declared type, so `option<stream>` returning `none` records an early value with no bindings. The later successful terminal holds `FinishedResult::Returned(index)` rather than another payload. Scalar terminals hold `FinishedResult::Payload`. Agent invocation sessions read these invocation records. RPC caller journals and entity-attributed tool sessions retain `StreamSessionRecord::RemoteResult`; their RPC and component-tool terminals refer to that entry, or carry an inline result when no journal record exists. Replay resolves the reference and the public oplog shows the stripped value. A tool session has a `Local` key but is not an agent invocation result. The outer native-tool client session is also an unattributed `Local` session, distinguished by its prepared `ExternalTool` target: its journal is written after the native entity terminal, which stays inline. An agent invocation return must have no entity attribution and an `AgentMethod` target. Lookup reports completion only from a terminal. Lookup, replay, public rendering and fork share `services/oplog/invocation_result.rs::resolve_finished_result`.

Replay mirrors the live order. The invocation's anchor opens at its `AgentInvocationStarted`;
replay consumes the terminal where the guest returns
(`get_oplog_entry_agent_invocation_terminal_in_open_anchor`), and keeps the anchor open while the
background work replays, so `Start`/`End` entries of the invocation that follow its terminal are
claimed under it. The read stashes the terminal (`stash_replayed_invocation_terminal`), and the
recorder at the return validates against it. Reading the terminal can put the cursor at the replay
tail and release a background call that waits for cursor progress, which then continues live and
switches the Store to live before the recorder runs. The stashed terminal therefore takes
precedence over the Store's liveness in `on_agent_invocation_success` and
`record_agent_method_failure`; only without a stash does a live Store append the terminal.
`close_invocation_anchor` closes it at the recorded `AgentInvocationSettled`
(`SettledAt::Recorded`) or at the replay tail (`SettledAt::ReplayTail`), where the Store goes
live, releases the retained `Start`s it owns and appends `AgentInvocationSettled` itself. The
walk runs inside an event-loop run (`SettlementWalk`), because entries before the recorded
`Settled` may belong to other work of the agent that must still replay. After `Settled` replay
runs the Store until the agent is idle, as the live serial gate does, before it reads the next
`AgentInvocationStarted`. The
abandoned-`Start` check (`replay_state/abandoned.rs`) runs at the anchor's close, not at the
terminal: the close classifies each retained `Start` by its recorded owner (see "Entry
ownership"), folds only its own, keeps another invocation's and agent-level work recorded after
the closing invocation started, and waits for an enclosing body that can still consume one. The
close moves the anchor to the owner map's `closed_invocations`; a later `Start` of that invocation
is work that outlived it, and the live end checks it. A settled-path
terminal closes its invocation the same way, except that a retained `Start` that would wait is a
divergence.

**Overlapping invocations.** Replay of an agent whose agent type is not `serial` runs in overlap
mode (`InvocationOverlap::Overlapping`). The `serial` flag can change in a component update, so
`worker/runtime.rs` resolves the mode of the revision replay starts at
(`component_metadata_for_replay`) and of the target of every update in `successful_updates`, and
passes them to `ReplayState::new_for_owner` as a `ReplayOverlap`. The cursor starts in the first
mode and switches at every `SuccessfulUpdate` it consumes to the target revision's mode: the history
after an update was recorded under that revision's flag. A new replay generation keeps the previous
generation's `ReplayOverlap`.
In overlap mode the replay driver may open the next invocation's anchor while earlier anchors are
open, and the readers of one invocation wait at the head for an entry that another open invocation
can still consume (`CursorTx::head_waits_for_another_invocation`) instead of reporting a
divergence: an `AgentInvocationStarted` waits for the replay driver; a terminal, `End`,
`Cancelled`, delivery marker or host stream frame waits for the invocation that owns its `Start`;
an `AgentInvocationFinished` or `AgentInvocationFailed` waits for its own open invocation. An
invocation's terminal read and its settlement walk pass another invocation's
`AgentInvocationSettled`, which only that invocation's close consumes. A passed sibling settlement
does not stop the walk: the walking invocation's retained End and discard can follow that settlement. "Can still consume" ends
when the other invocation's close begins (`OpenInvocation::begin_close`): an entry it left
behind is then a divergence. Two recorded fields name the invocation of entries that are not `Start`s: the
retry-policy entries (`SetRetryPolicy`, `RemoveRetryPolicy`) record the `DurableInvocationId` of
the guest import that made the change, and a guest stream observation of the primary Store
(`StreamConsumerObservation::Guest`) records the `AgentInvocationStarted` of the reading invocation
in `invocation` (`DurableWorkerCtx::guest_stream_observation`; entity bodies record none, their
scope tells their reads apart). A tool attachment read that the guest starts in one invocation and
finishes in a later one records the invocation that consumes it: the delivering read sets it
before its observer is registered (`tool/input.rs`), and replay checks the recorded value there.
Preparation compares only the boundary (`StreamConsumerObservation::same_read_boundary`). A
durable-session receive that a guest read starts in one invocation and completes in a later one
also records the consuming invocation: the read that completes the receive sets the record's
observation (`PendingConsumerObservation::consumed_by`), preparation compares only the boundary,
and the read that delivers it checks the recorded value (`RecordedDelivery`, in
`durable_session/`), because replay can complete the receive from the journal before the read
that consumed it in the recorded run. A positional reader of the primary Store refuses a retry-policy
entry that records another invocation (`PositionalInvocation::refuses`): it waits for it in overlap
mode while that invocation can still consume it and reports a divergence otherwise, also for a
serial agent. A serial agent keeps the strict order: another invocation's boundary at the head of
an open invocation's reader is a divergence. Unit tests: `replay_state/tests.rs`
(`overlapping_invocations_read_their_own_terminals_and_settlements`,
`a_serial_agent_reading_another_invocations_terminal_is_a_divergence`,
`invocations_overlap_after_an_update_that_makes_the_agent_type_not_serial`,
`invocations_after_an_update_that_makes_the_agent_type_serial_must_not_overlap`,
`a_retry_policy_change_of_another_overlapping_invocation_waits_for_it`,
`a_retry_policy_change_of_an_exited_invocation_is_a_divergence`,
`a_serial_agent_rejects_a_retry_policy_change_of_another_invocation`,
`a_guest_stream_read_of_another_overlapping_invocation_holds_the_settlement_walk`), and
`retry_api.rs::a_replayed_change_of_another_guest_call_is_a_divergence`.

The status fold keeps every invocation that started and has not settled in one set
(`AgentStatusRecord::running`, a `RunningInvocations` keyed by the `AgentInvocationStarted`
index), each `Executing` until its terminal and `Settling` from a terminal with
`awaits_settlement` until its `AgentInvocationSettled`. The agent is `Running` while the set is
not empty, so interrupts,
`simulated_crash`, assignment recovery after an executor crash and retirement treat a draining
agent as running; after a restart the drain resumes without an outside activation. Lifecycle
predicates for "a result is recorded and the drain has not settled" use that status, not the
Store's `result_recorded_at_return` flag, which stays set after `Settled`.

A give-up during the drain never replaces the recorded result, but it is visible. The trap handler
records the give-up `Error` with an exhausted retry state (`drain_give_up_retry_state`). The
invocation result fold keeps each settling result in the same set (`InvocationRequests::running`,
stored as `AgentStatusRecord::running` and in the persisted result index metadata) and turns every
`Completed` result that settles into `InvocationEnd::BackgroundFailed { failure }` at an exhausted
`Error` that names no invocation and no entity body, or at an `Exited`. A rejection ends the
executing invocation it names; an `Exited` fails the executing invocations and keeps them in the
set. `terminal`
stays the `AgentInvocationFinished`, so every reader of the recorded result still finds it. The
background failure stays when a revived agent later writes `Settled`: every result changes at the
entry being folded, and the recent results (`InvocationResultMembership`) are ordered by that last
change (`InvocationResultPosition::last_change`), so the persisted result index is complete only
when it covers every change the recent results dropped. A same-key lookup returns the result
with `AgentInvocationOutput::background_failure`; when the gRPC `Await` admission refuses a failed
or exited agent, it looks up the same-key result and returns a recorded success (a recorded
failure keeps the refusal). Retained work that
a later invocation drives fails that invocation: before its terminal the `Error` names it, after
its terminal the give-up is its background failure. Unit tests: `worker/status/tests.rs`
(`a_give_up_while_a_result_settles_is_its_background_failure` and its neighbours); executor test:
`background_work.rs::a_trap_after_the_result_keeps_the_result`.

Failures after the result never replace it. A trap during the drain goes through
`on_invocation_failure` with the retry policy; reconstruction replays the invocation, consumes
its terminal at the return and continues the background work live, so the method body does not
run again. Giving up marks the agent failed and fails the queued invocations
(`store_queued_invocation_failures`), but publishes no failure for the recorded invocation.
`PermissionDenied` and `InvalidRequest` after the result are ordinary traps: no
`CancelPendingInvocation`, no error attributed to the invocation. An interrupt or suspension
during the drain stops the agent; resuming it reconstructs the same way. An interrupt fails the queued invocations, on the
running drain and on the delayed-retry path alike. The authority of the invocation ends at the
return (see the authority bullet in "Invocation attribution and per-invocation state");
`invocation-id()` stays the method's.

A pending interrupt, restart or suspension can write `AgentInvocationSettled` without another
Store drive for a live result recorded in this run. All four proofs are required: its guest and
store work ended naturally; every durable `Start` attributed to its exact invocation anchor has
an `End` or `Cancelled`; no accepted or provisional tool child remains; and its stream session
is absent or already finished. The call proof includes buffered entries and historical custom
and observational ownership. Unknown ownership, storage errors and unfinished sessions are not
completion. Recovered invocations take the ordinary replay path. A poisoned driver's task-group
retirement is not evidence that guest work ended naturally. After cleanup awaits, recheck schema
output failure, owner failure and the current stop before appending. Commit before honoring the
stop; do not drive the serial idle gate or return to selection. Unfinished siblings keep ordinary
failure and reconstruction handling after physical Store disposal. A completed ephemeral method
archives without an `EphemeralCannotSuspend` error. A completed ephemeral constructor keeps its
result, but discarding its Store fails the pending method through the ordinary fail-stop path;
it cannot leave an executable owner for warm resume. The post-return capacity check is absent: the zeroed epoch deadline enforces
capacity at the next guest instruction, not while recording completed work.

Tests: `tests/background_work.rs` (`the_result_arrives_before_the_background_work_ends`, the
restart rows `a_restart_*`, `a_trap_after_the_result_keeps_the_result`,
`a_transient_failure_in_the_drain_is_retried_and_keeps_the_result`,
`an_interrupt_during_the_drain_keeps_the_result`,
`an_interrupt_while_the_drain_waits_to_retry_fails_the_queued_invocation`,
`an_interrupt_while_the_drain_only_waits_is_not_ignored`,
`a_timer_in_the_drain_resumes_the_suspended_agent_by_itself`,
`the_invocation_and_tail_work_limits_do_not_bound_the_drain`),
`tests/scope_cards.rs::{lent_scope_card_is_cut_off_at_the_callee_export_return_live_and_after_restart,
lent_scope_card_handles_are_refused_after_the_callee_export_return_live_and_after_restart}`, and
`tests/invocation_context.rs::background_work_after_the_method_returns_reads_its_invocation_live_and_after_restart`.

## Durable RPC exactly-once

Durable-source awaited dispatch commits an immutable `AwaitedRpcRecord::Bound` after authorized target preparation and before sending. The binding fixes both incarnations, the scoped key, method, input, starter principals and streaming origin. Repair must reuse that exact preparation; a missing or mismatched preparation refuses without creating another target. Ephemeral sources keep ordinary authorized, exact-pinned dispatch because their history is not durable proof.

The target's internal awaited-RPC relay verifies committed retained source evidence between two fresh live shard-epoch reads. Dispatch requires the typed `Start` and binding; cancellation additionally requires its matching intent-bearing `Cancelled`. The relay derives target authority from those records, not asserted wire principals or a trusted connection. A reservation is inert protection, not invocation acceptance. The call's own task reserves before each dispatch, so a refused reservation is the call's ordinary RPC error and a transient one takes the call's retry policy. An epoch mismatch is `ShardingNotReady`, which is transient. The target state actor serializes reservations, admission, observation and cancellation; a fence invalidates even an already verified but uncommitted admission. Read-only followers and cache hits retain their own exact observation receipt, so retry after cache loss returns the original output and cancelling the observer never cancels its shared execution owner. A streaming attachment must retain the same binding and origin. Missing or recreated targets refuse without creation or a definitive cancellation acknowledgement.

`wasm-rpc.get-by-id` binds the existing agent's recorded component revision and schema together with its fingerprint. Live binding authorizes against that recorded owner; method validation and stream classification must not use the type's current implementer. The durable result records the schema, type ID, environment and fingerprint. Completed replay reconstructs that binding without current-deployment resolution. A missing or wrong-type ID returns not-found without creation. The import is async: the lookup, authorization and binding run in an attributed, non-cancellable Store task, and the original accessor delivers the resource. A not-found or denied result records its span finish in the `End` through `complete_access_deferred_with_span`. The post-`End` schema rebuild runs in `delivery.continue_with`, so its failure suppresses the armed delivery.

Concrete durable client creation calls `Rpc::create_and_initialize` and waits for the child's
recorded constructor outcome. Explicit creation requires `Invoke` on `Any` for the concrete child;
later method calls still require their concrete method permission. The connection's `WriteRemote`
Start commits before dispatch and supplies the derived creation key. Its `HostResponseGolemRpcCreate.result`
records success with the actual fingerprint, or a terminal constructor failure or permission
refusal. Infrastructure errors and interruption leave the call incomplete. Repair reuses its
Start and key. Completed replay returns the recorded success or failure without contacting the
child; a reconstructed successful handle retains that fingerprint for existing-only reactivation.

Async `wasm-rpc.upsert` retains its type-lookup prelude and connection in an attributed, non-cancellable Store task. It captures identity, environment and the owner's pinned metadata before yielding, then synchronizes authority at connection admission after the prelude. A grant revoked during preparation cannot create a target. Successful preludes settle host-internally without a guest observation marker; typed preparation errors deliver through the prelude at the original accessor. Durable targets retain the original Start-derived key, initialization wait, actual demand and recorded environment/fingerprint. Completed replay performs no creation; incomplete repair keeps its original Start. Ephemeral targets remain logical proxies. Dropping the guest future abandons observation, not the admitted work. Binding resources use the same accessor-owned transfer and cleanup as self binding.

Async `wasm-rpc.bind-self()` binds the current durable incarnation without creating, starting or waiting for it. It takes no type argument: the host derives self from the owner context and retains a non-cancellable local binding call in an attributed Store task. Its Start records the ID, environment and fingerprint. Completed replay and incomplete repair reconstruct that same binding without target contact, even when a fork changes the current owner. The original accessor constructs the resource after delivery admission. A tail-registered terminal-consumed hook transfers ownership on both normal delivery and cancellation of an already-lowered result; the cancelling guest must dispose that result. Abandonment before transfer queues resident cleanup against the captured invocation and span, with a span check before deleting a reused table rep. Completion observation still records delivery or discard independently of resource ownership.

Outgoing calls record the caller's call tree in their `Start` request (`outgoing_ancestors`: the calling invocation's tree plus itself; a schedule sends an empty tree), so replay and repair resend the recorded tree. A self-call is not trapped: it reaches the target's admission and gets the typed, permanent `reentrant-call` where it would wait. A target's `PendingBoundFull` is retried with the same key, never sooner than its `Retry-After` (`rpc_retry_floor`).

Typed clients in every SDK validate the type parsed from the returned recorded ID before constructing the client. They reuse the returned connection rather than creating another target. Rust and MoonBit expose fallible `bind_self()`, TypeScript and Effect expose `bindSelf()`, Go exposes `BindSelf()`, and Scala generates `bindSelf()`. Use these for constructor self-scheduling. Do not replace the returned recorded ID with a separate current-environment read. Later scheduling still checks the exact method authority. Ephemeral clients without a fixed target remain
logical per-invocation proxies. Fixed ephemeral handles remain observation/control identities,
and `create_demand` remains non-running preparation.

Method permission checks run inside `ResolvedCall::Live`, after resolution. Denials use
`persist_*_denial_from_begun` on that already-begun call. Recorded calls, including incomplete
repairs, retain admission without re-authorizing.

1. The caller opens a durable call; its own `Start` index is the call identity. Live
   computes the request when it appends the `Start` (`start_live_at_index`), so the request
   can embed the index; replay reads the index from the claimed `Start`.
2. `IdempotencyKeyPosition::derive(start_index)` (`durable_host/mod.rs`) yields
   a key derived from the caller invocation key and this call's own physical `Start` index.
   Incomplete-call repair reuses that `Start` and key. Streaming RPC also uses the exact `Start`
   index to distinguish concurrent calls. Its session descriptor excludes retry tracing and
   canonicalizes environment ordering while retaining execution-relevant configuration.
3. Caller state that the target may depend on is committed before the first dispatch.
4. The target persists `PendingAgentInvocation` (durable acceptance) and later
   `AgentInvocationFinished`; same-key arrivals attach to that one invocation/result.
5. Replay of a completed call returns the recorded `End`; replay of an incomplete call (`Start`
   without `End`) re-dispatches with the **same** key (`InvocationFreshnessDisposition::MayExist`,
   the default). RPC is a `WriteRemote` call, so repair completes the existing `Start`.
6. Only the first live dispatch to an ephemeral target may use `KnownFresh`
   (`durable_host/rpc/`), after a `DurableOnly` commit makes the caller's `Start` durable.
   Streaming RPC consumes this hint during target preparation, before it builds stream mappings
   with the returned fingerprint; the subsequent invocation uses `MayExist`.
   Every repair, retry, and replay dispatch uses `MayExist`. An ephemeral target's
   ID is `AgentId::ephemeral_invocation` of the request key's `owner_key(operation)`
   — deterministic, never random.
7. A durable call is pinned to the incarnation its activation recorded. The recorded activation
   (`golem::rpc::wasm-rpc.activate`, live or repaired) is the only step that may create the
   target. Re-activating a replayed `ReplayPending` target (`activate_rpc_target` with the
   recorded fingerprint) builds a `ReplayedDemand` and sends no create request. Every scalar
   `trigger` / `invoke-and-await` dispatch then carries `expected_callee_fingerprint`; ephemeral
   targets carry none. `schedule` always pins its target: for an ephemeral target, the
   fingerprint of the instance its `create_demand` prepares at schedule time. Pinned local
   dispatch (`services/rpc/direct.rs`) resolves the callee only through
   `get_existing_with_fingerprint` and never creates it, and the local streaming path uses
   the exact-existing lookup too. An unpinned ephemeral call may still create its instance, keyed by
   the owner key of its `request_key`. Pinned local dispatch holds no task-scope bind, so a deletion
   can still finish between the lookup and the enqueue; a refusal before admission is therefore
   answered with `Worker::deleted_incarnation_as_not_found`, which applies the same
   `pinned_deletion_refusal` rule as admission. Remote dispatch sends the fingerprint in
   `InvokeAgentRequest.expected_callee_fingerprint`; the worker service checks the incarnation
   before it validates the method, and the target executor applies the same existing-only check.
   Both pin the incarnation before they validate the method against its revision. A deleted
   or re-created child therefore fails the call with `RpcError::NotFound`, which is permanent
   and recorded in the call's `End`; a call that meets a deletion still running gets the
   refusal an unpinned caller gets. The method never runs on another incarnation, and an
   executor restart does not create the deleted child again.

`trigger` and `schedule` (`golem::rpc::wasm-rpc`) return an `invocation` handle only after the
target durably accepts the invocation; their `End` records the accepted invocation ID
(`GolemRpcInvocationAccepted`), and completed replay rebuilds the handle from that ID without
contacting the target. The `End` records an error only when no invocation was admitted: a
permanent refusal, or an exhausted failure to prepare an ephemeral `trigger` target (preparation
never starts execution). A transient failure of the dispatch may come after the target committed
the invocation, so it is never recorded: `trigger` retries it in the call, and once the retries
are exhausted it traps (`permanent_refusal`) and leaves the `Start` incomplete; `schedule` traps
at once. The in-call retries and the trap share one retry state (the trap's `retry_from`), so a
policy that the in-call retries exhausted stays exhausted and the calling agent fails; a repair,
when a trap policy or a resume allows one, sends the same key. The guest never gets an error for
an invocation that the target holds. The handle's own operations live in
`durable_host/rpc/invocation/mod.rs`.
`get`, `id` and dropping a handle are local and record nothing; dropping a handle, or
abandoning its `await`, releases only the observation and never cancels the invocation.
`status` and `await` are `ReadRemote` calls (`golem::rpc::invocation`), so replay returns the
recorded status or result rather than the current one. `cancel` is a `WriteRemote` call.
Repairing an incomplete handle call sends the same ID-addressed request again and never
resubmits the invocation: an incomplete `await` attaches to the same existing invocation, and a
repaired `cancel` that the first attempt already withdrew answers `false`. The target
authorizes every handle operation (recorded immediate caller or management permission) before
it discloses the invocation. An operational failure (an unreachable or rerouted target, an
unestablished owner) is asked again in the call under the agent's retry policy, which appends an
in-call retry `Error` (with `retrying_start_index`) per attempt; once the retries are exhausted it
traps and leaves the `Start` incomplete. It is never recorded as the call's answer.

### Pending RPC waits and proactive suspension
`OwnerExecution` shares one `OwnerSuspension` authority across the primary, entity and native
participants (`worker/instance/mod.rs`, `worker/suspension.rs`). A current runtime blocked witness
is necessary but insufficient: every admitted participant must be accounted for, with no active
outer poll or unclassified non-root work. Unknown work, preparation and borrowed synchronous
RPC waits veto automatic suspension; raw sync RPC does not automatically suspend.
Owned async RPC activities become eligible after their grace period; the owner rechecks while
other work vetoes. Owned timers (including the narrow P2 timer-only poll/block dispatcher) and
promises provide deadline/activation evidence. This is not general P2 readiness adaptation.
Durable source reads bind to their exact runtime transfer activity and retain the read future.
Only an established source wait can be passive. A wait for locally registered external inline
input and its descendants (session-protocol input over gRPC or WebSocket, Durable Streams input
slots) is a promise-like wait with no deadline of its own (`SourceWaitWake::OnInput`): every
accepted external append wakes the owner through `DurableStreamStore::set_input_wake` and
`ExactExistingDelivery::Resume`, and replay reads the committed input. Agent-hosted input,
invocation output and attached downstream waits qualify with a durable timed recheck
(`SourceWaitWake::Recheck`). The invocation has not returned, so a serial agent stays busy and its
other calls stay pending. Active journaling, publication and settlement
are not passive waits. Root/result return alone is not idle.
`RuntimeStore::drive` persists the earliest timed wake, then revalidates the same activity revision
and eligibility before committing timestamped suspension. Activity changes invalidate stale
evidence. Existing interrupt/retirement precedence and discard/replay reconstruction remain
unchanged; there is no new cleanup or lifecycle protocol. Borrowed waits in
`durable_host/suspendable_wait.rs` observe only readiness and interruption.
See `reference/rpc-suspension.md` for timing and admission details.
Exactly-once describes the *target's logical execution and effect*, not attempts or packets. Tests:
`tests/rpc.rs::counter_resource_test_2_with_restart`, `failed_ephemeral_invocation_retry_does_not_reexecute`,
`ephemeral_rpc_invocations_get_distinct_final_identities`,
`reacquire_permits_restart_preserves_accepted_queued_live_invocation`, and
`tests/api/mod.rs::lost_card_transfer_response_converges_after_source_and_target_restart` (a wrapped
worker proxy drops the response; after both sides restart the proxy has seen *two* identical
attempts while the target oplog holds exactly one `CardTransferred` — attempts ≠ executions).

Ephemeral targets are deliberately fail-stop: a same-key retry does not re-execute accepted
incomplete work, but eventual completion is not guaranteed because the target has no durability
to resume from. An agent calling itself is rejected ("RPC calls to the same agent are not
supported"); an entity body's synchronous call into its owner must pass
`OwnerLane::ensure_synchronous_owner_call` (`WouldDeadlock` otherwise).

## Snapshots and updates

`EveryNInvocation` counts per agent, not per residency. The status fold keeps `invocations_since_snapshot`: `AgentInvocationFinished`, agent-level `AgentInvocationFailed` and pre-execution invocation rejections add one, including constructors and returned method errors; entity-body failures and traps do not count. The invocation-result fold decides which rejections count, so a rejection after user cancellation does not count. The counter is serialized in `AgentStatusRecord` with its oplog index, in both the status cache and checkpoints. A written `Snapshot` resets it. The loop reads the folded status after completion, so a rebuild, unload or executor restart cannot reset the count. A declined, blocked or failed save writes no `Snapshot` and retries after the next completed invocation, not immediately in an idle loop. A trapped save reconstructs the Store before the next invocation; a decline does not.

Snapshot save/load runs guest code in a third mode: it neither appends nor consumes durable-call
oplog entries (`DurableCallSession` executes with `CallRecording::Unrecorded`; `durability_is_suppressed`
is exactly `snapshotting_mode`).
For now, both hooks also run read-only: `lower_invocation` gives `save-snapshot` and
`load-snapshot` a `read_only_method`, so every `WriteLocal`/`WriteRemote` call (outgoing HTTP,
RPC, promise and wallet writes) is refused with `AgentError::ReadOnlyViolation` before it opens a
call. The tool-attachment constructors (`create-stdin`, `create-stdin-from-stream`,
`create-output`) open no durable call in snapshotting mode, so they check `check_read_only_allows`
themselves before they create anything. A refused save gives no snapshot: a periodic save emits a
`save-snapshot` log event with the error and restarts the agent, and a manual update fails. This
is an interim restriction, not the permanent contract of the hooks: tool calls from snapshot
functions are still open work, and the load hook is planned to gain scheduling.

Which history the new instance replays is decided in `Worker` construction (`worker/mod.rs`,
`create_instance`, through `Worker::decide_start`, which uses the folded rejections and calls
the pure `worker/snapshot_selection.rs::decide_start`). The status keeps two automatic snapshot
records: the last one, `last_automatic_snapshot` (an `AutomaticSnapshot` with its index, time,
revision, filesystem snapshot name and confirmation), and `previous_usable_automatic_snapshot`,
the newest usable one before it. A record is usable when it has no filesystem snapshot name, or
when a `SnapshotConfirmed` entry confirms its name. `select_automatic_snapshot` takes the first of
the two that `passes`: it is usable, has the current revision, is not in the rejected set, is not
unavailable for this start, is not the selected record of a live `FailedUpdate` with
`SnapshotFault::Unavailable`, and has no name when filesystem snapshots are disabled. An ephemeral
agent never has an automatic record: `resolve_agent_properties` gives it
`SnapshotPolicy::Disabled`, because a start from a snapshot record skips the initialization that
the replay of an ephemeral agent needs, and that replay then fails.

A `Snapshot` record has a `state` of one of two kinds (`SnapshotState`): `Application`, the
bytes and MIME type that `save-snapshot` returned, or `RuntimeImage`, an image of the Wasm runtime
state in the payload with its size, a `base` (`Full`, or `Link` to an earlier image), a `binding`
(component revision, Wasm hash, image format version), the BLAKE3 `digest` of the bytes and the
`open_entries`: the indexes of the earlier entries that were still open, split into the
`AgentInvocationStarted` entries of the open invocations, with the entries of the results that some of
them already returned, and the entries of calls in flight. They are
in the record so that a start knows what to replay before it reads the image. Both lists are empty
in an image of an idle agent; "Images of invocations in flight" below describes the others. The payload holds a list of Stores (`codec::StoreImage`) with
exactly one, the agent's own. The public oplog shows an image without its bytes. An agent type declares the kind of its periodic
snapshots in `enabled-snapshotting.kind`. Every SDK writes a concrete kind: a declared one, or
`Application` when the user wrote custom save and load hooks and `RuntimeImage` otherwise. `None`
takes the executor's `default_snapshot_kind` (`RuntimeImage`), resolved per agent by
`acquisition.rs::resolve_snapshot_kind`. A snapshot-assisted automatic update cannot use an image,
so it needs `Application` snapshots; with images it replays the full oplog. The kind chooses
only what periodic snapshots hold: a manual snapshot-based update calls `save-snapshot` on the
source and `load-snapshot` on the target whatever the kind, so the SDKs keep their save and load
(custom hooks or a derived snapshot) also for a `RuntimeImage` type. The `AutomaticSnapshot` of
the status records the kind, and the base of a link. For a durable agent whose effective
snapshot policy is enabled and whose kind resolves to `RuntimeImage`
(`acquisition.rs::takes_runtime_images`, `durable_host/runtime_image`), instance creation keeps
the memories right after the core initializer as the base of full images
(`recovery::keep_initial_bases`, right after `finish_bootstrap_phase` in `worker/runtime.rs`),
before any load, so an agent that starts on a snapshot-based update captures images too. Other
agents keep no bases, so the image default costs them no copy, and a capture without bases
declines. A start that restores an image without kept bases, for example after its kind changed
to `Application`, takes temporary bases from the fresh instance in `recovery::restore` and drops
them after the restore.
A base (`memory::MemoryBase`) is the memory's data image, which the module keeps and the fork's
`Memory::snapshot_data_image` gives without a copy, and the pages in which the base differs from
it. Keeping the initial bases copies only the pages that pagemap shows written, so a cold start
pays nothing for the image's size. Wasmtime maps the data image copy-on-write and the executor
never maps a live memory again, so a page that pagemap does not show written since instance
creation holds the image's bytes (zeros outside the image) in the live memory and in every base of
the agent; a memory that Wasmtime initialized by writes instead lists those pages as written. Where pagemap cannot be read, a base is a
copy of the whole memory and a capture compares every page.
`take_guest_snapshot` captures the idle instance in place of the save hook: XORed page deltas of
each memory against the initial bases (full) or the last full image (a link), comparing only pages
that pagemap shows written. A link holds every page that changed since its full image, so a restore
reads at most two images and decodes each once; the next image is full after
`runtime_image_links_per_full` links, or when the last link's compressed pages are as large as the
full image's. Each link records its ordinal on the full image, so a restored agent keeps
the count. An image also holds globals, tables, dropped segments, the GC heap as it is (the capture runs no
collection: one that the oplog does not record would change how the live heap grows afterwards
compared with a restore or a replay) with its size and the live set that its last collection
measured, which decide whether a later allocation collects or grows the heap, the handle tables, host-resource records
and the agent-wide host state that only guest host calls set and that neither the status nor the
oplog after the image rebuilds: the retry policy overlay of `set-retry-policy` and
`remove-retry-policy` (`runtime_retry_policy_mutations`, removals kept) and the setting of
`allow-forwarding-trace-context-headers` (`codec::HostState`; `recovery::host_state` reads it, a
successful restore writes it back). Other agent-wide state needs no field: secret stand-ins,
resolved names, wallet cards and revoked cards come from the status or the `Snapshot` entry, and
the scope identities are host-internal. A new host call that sets agent-wide state without such a
source must add a field. A
declined capture takes no snapshot this interval. The host-side image buffers take executor memory beside the agent's
own memory, so each part is reserved with memory admission (`ActiveAgents::try_acquire`) before
it is allocated. Instance creation plans the kept bases with one pagemap read
(`AgentImages::plan_initial`) and reserves what the plan copies. A capture of work in flight first
reserves a bound of the records of the invocations and the open streams (`suspended::copy_bound`),
whose span chains repeat their shared ancestors, and later one of the records of the guest tasks and
the open entries (`suspended::task_image_bound`). The grant of the image takes both over with these
records. Each capture reserves a bound of the
state copy (the store's GC heap capacity, the table entries, the entries of Wasmtime's table of tasks and
waitables, and a fixed allowance,
`state::copy_bound`) and the unread stream data of the image before it copies the state, then a bound of the encoded pages and of the pages
a full image adds to the bases before it encodes, and shrinks to what the image holds
(`RuntimeImage::held_bytes`); the encoder writes into a buffer of `compress_bound` plus
`ENCODE_SLACK`, so it never grows. It reserves a bound of the host resource records before the
recipes record them (`recipes::record_bound`: `RECORD_ALLOWANCE` for each record, plus two copies
of the data that the `copies` of a `Plain` recipe counts, such as a value body). After the host
resources are recorded the host handles are dropped, the copy of the retry policy overlay is reserved before it is cloned
(`recovery::host_state_bytes`), and `PendingImage::reserve_write` reserves the exact serialized size twice: the bytes and the payload,
then the payload and the payload store's copy, because `entry` drops the bytes before the upload.
The image bytes start with the bytes that the decoded image holds, as a little-endian `u64`
(`RuntimeImage::decoded_bound`). A restore reserves the payloads before it downloads them and those
decoded bounds before it decodes them, keeps a grant of the decoded chain until it drops the chain,
reserves the host resource records while the recipes recreate them, and reserves the decoded pages and the copy of the GC heap that it hands to
Wasmtime (`restore_bytes`). Grants shrink to what stays kept (`AgentImages::settle_retained`). Without memory, the start keeps no bases and takes no
images, a capture declines, and a restore makes the image unavailable for this start. A full image becomes the base of the next links
only after its record commits; the base then copies the image's changed pages. A start that selects an
image record reads the entry chain back to its full image (the reader accepts at most 256 entries),
downloads the payloads concurrently, checks each payload
against its own entry's digest and the binding, and restores it in place of `load-snapshot`: it
writes only the final bytes of each page that an image of the chain stores, so its cost follows
the stored pages, not the memory's size. A transient oplog read or a payload store failure
makes the image unavailable: as for an application snapshot whose payload store failed, the start
skips the record (`mark_periodic_unavailable`) without rejecting it. Any miss, and a restore that broke the instance, is a
failed load: the start rejects the record (`PeriodicSnapshotRejections`) and falls back, on a new
instance, to the previous usable record, the authoritative baseline or a full replay. A snapshot-assisted update selects only `Application`
records, because it hands the record to the target's load hook. Both kinds are hints; a cut that
keeps a link without its base is valid, and the image then counts as a miss.

#### Images of invocations in flight

With `oplog.runtime_images_in_flight` (off by default), the loop also takes images while
invocations run (`invocation_loop/busy_period.rs`, `runtime_image/suspended.rs`). An image is due
when the snapshot policy says so, and when the agent is ready to suspend: the suspension policy
asks `RuntimeStore::before_suspension`'s hold for each suspension, and the hold gives true while the
oplog has an entry that the last attempt does not cover. The loop writes an image only when the
oplog has work after the record that the next start would select, so an agent that only waits
writes one image over many suspensions. The loop runs the Store until the guest blocks, then
captures the guest tasks through the fork's `capture_suspended` together with the state above. An
image in flight also covers a snapshot that the queue already holds, so the loop removes that one.
The capture carries a stream or future whose two ends the guest holds, also at idle, and one whose
other end is in the host when the executor can make that end again (see below). It declines a guest
subtask.

Every durable call in flight must be one that a start can issue again from its recorded `Start`:
timers, promise `get`, `invoke-and-await`, the `await` of an invocation handle, an HTTP
`client.send`, the two receives of a websocket, the `execute` and `query` of a database connection, and
the reads of a result stream (`is_reissued`). Any other open call, such as a running tool, postpones the image,
and so does a task of the host that is still in the Store. That can be the task that wrote the last
entry, whose end no entry records. So the loop tries again at the same end of the oplog, but only
`IMAGE_RETRIES` times, with the wait doubling from 20 ms to 1 s. Then it waits for a new entry, which
gives the retries again; `golem_runtime_image_postponed_total` counts these by
function. An agent that is ready to suspend does not wait for the retry time: the loop makes one
attempt when the oplog has a new entry, and then the agent may suspend with or without an image
until the oplog has another one. An attempt that the snapshot policy made for that entry counts
too. A retry ends the run of the Store, but keeps its next suspension check
(`RuntimeStore::keep_suspension_check`), and waits while a suspension registers its waits or
schedules its wakeup (`RuntimeStore::suspension_turn`), so retries do not put off the suspension. The image holds the call trees (`CallTrees`) of the waiting calls and the state of each
open invocation (`codec::InvocationImage`), and the record names their entries in `open_entries`.

A `Start` without a terminal is not always a call in flight. The guest drops a custom durable
invocation without a terminal when its body loses a race, and a crash leaves the calls of a body
without one. `CallTrees::find` does not count a custom durable invocation that the guest no longer
holds (`active_custom_invocations`), nor the calls whose owner is such an invocation or one that
ended. The record does not name them, so replay skips them with the rest of the prefix. A call of a
dropped body still postpones the image while its host work runs: that work is a future in the Store
that the capture does not know. It also postpones the image while its cancellation waits in the
queue of dropped calls (`DropEventQueue`). A begin that the guest dropped postpones the image until
its entries are recorded, and for as long as it is queued when the recording failed, because only the
queue knows of that failure. An open custom durable invocation postpones every image.

A receive of a websocket that loses a race has no terminal either (`LeaveIncompleteOnDrop`), and a
full replay claims its `Start` and drops it again. Its session tells the `DropEventQueue` of the drop,
live and in replay, and `CallTrees::find` then does not count the `Start` as open (`LeftIncomplete`). It
needs that proof: a receive whose drop is not known postpones the image. A start from an image did
not see the drops before it, but the image names each open call that the guest had not dropped, so a
receive before it that it does not name was dropped. This holds for the two receives only
(`ends_with_its_drop`), because they run in the call of the guest and leave no host work.

A Store task runs each database operation, also after the guest dropped it. The capture knows the
tasks of the operations that can run again (`OperationTasks` in `rdbms/access.rs`), and declines when
the guest does not wait for one of them. The task of any other operation (`query-stream` and all that
a transaction does) is a future that the capture does not know, and an open transaction declines too.
A statement runs again from its recorded request, but the oplog does not keep each parameter as the guest
passed it: a surrogate or a date that is not at midnight of Ignite, a bit string that does not fill its last
byte, a decimal with a negative scale, a signaling NaN in a half vector. The guest's call checks its
parameters (`RdbmsRequest::keeps_params`; `RdbmsType::record_keeps` looks only at the parts that the codec
can change, and a unit test compares it with the codec) and names itself in `AlteredStatements` until it
has the result, which postpones the image. A full replay is not affected, because the guest passes the parameters again.
The `Start` of a read of a result stream has a parent, the completed `query-stream`, and still is a
root of the call trees (`reads_result_stream`): its own id names its invocation. The parent lies in the
history that the image replaces, also for a read that comes after the image, and replay accepts such a
parent only there (`ReplayCursor::is_replaced_parent`), only when that entry is a `Start` and no revert
dropped it. The rule names the calls that need it (`uses_result_of_parent`): these reads, and the
statements in a transaction, because an image holds a closed transaction and a statement in it is still
recorded, with its failure.

A start from such a record uncovers the open entries in the skipped prefix, so the cursor reads
them, and only them, before it reads the entries after the record (`runtime_image/open_entries.rs`).
The restore puts the guest tasks back, and each waiting call claims its retained `Start` as a full
replay would: it takes a terminal that lies after the record, or runs again live. The `End` of such
a call therefore can lie after a `Snapshot` that lies after its `Start`. HTTP and RPC call counts
of an invocation start at zero after a restore, as in a full replay. A new kind of reissued call
must keep its identity in its `Start`, and must not depend on host state outside the image.

An invocation whose export returned stays open while its background work runs, and an image holds it
too (`InvocationReturn::Recorded`). Its record names the `AgentInvocationFinished` or
`AgentInvocationFailed` next to its start. Replay begins the invocation as returned: the authority
cut-off applies at once, and the invocation takes its result from the recorded terminal without
waiting for its export (`recorded_result` in `worker/invocation.rs`), because Wasmtime runs no
restored task before every open invocation started. The export call of its task then ends with
`TaskAlreadyReturned`; a tail activity keeps the invocation from settling until that task runs. Each
waiting call keeps whether the guest made it before the cut-off (`HostCallImage::before_cut_off`).
Between the return and the recorded result, an image is postponed.

An invocation whose method returned streams has no terminal while the guest writes them, so its image
is `InvocationReturn::Streaming`, and its record names no result. The session of the invocation has
the result. Replay begins such an invocation as returned too, and puts it in `Draining` with the
recorded result without its streams. The invocation deadline ends only with the recorded result, so
this invocation gets a whole new one, as in a full replay, and an `InvocationReturn::Recorded` one
gets none. On a serial agent the invocation keeps its authority while the guest writes, so the
cut-off does not apply there. An image of it is postponed while the result is not in the session
yet, on a serial agent also after a result whose type holds a stream and whose value has none, and
also (`OpenOutput::record` and `result_outputs`):

- while the host takes an item from the guest, or has items that the history of the stream lacks.
  A byte stream collects a batch for up to 50 ms before it records it;
- after the guest closed the stream or gave its outcome, until the history has the terminal;
- when the history has the terminal and the guest still has to repeat something that it did before
  the crash: to write a recorded item, or the invalid one that ended the stream, or to give the
  outcome of a stream that it ended itself (`reached_end`). The restored end of such a stream would
  refuse an item that the host took before. A restore rejects an image like that too;
- when the type of the items contains a stream;
- when the invocation also writes a stream that is not in its result, such as one for a tool call or
  for a reader in the same agent, or when the task that writes the result to the oplog failed.

The executor gives an identifier to each host end of a stream or future that the guest gets and an
image can hold (`HostEnds` in `p3/http/in_flight.rs`, `set_host_end_id`). A capture turns each
identifier into a `HostPart`, and an end without one, or a Store task that belongs to no such end,
postpones the image. A restore makes new producers, and the task behind them starts when replay
begins the invocation that owned it (`start_tasks` in `InvocationCall::begin`):

- A send without a response needs its whole request body in the oplog. It goes out again from its
  record, with the same idempotency key, as a crash repair does (`send_again`).
- An open response body keeps how many bytes the guest has and their digest, not the chunks. The
  record names the consume-body `Start` and at most the one chunk that the guest has not received
  (`FeedingCall`), so it does not grow with the body. The task asks for the rest with `Range`, and
  checks the digest when the server sends the whole body.
- A transmission future is wired to the send that runs again, or its task restarts and claims its
  recorded `Start`. An image that does not know the result takes it as a success, because the whole
  request body was sent. A replay does not send the request again: it takes the result from how
  the guest ended the body. So a transmission that failed postpones the image, and so does one of a
  request body without a known clean end.
- A `cancel-requested` future waits for the delivery of its invocation, which that gives when it
  continues (`image_cancel_deliveries`).
- The durable stream that the guest reads, the input of its invocation or the result of a call,
  and the future of its outcome keep only the session, the stream in it and how many items the
  guest consumed (`durable_session/input_image.rs`). The restore opens the session again and skips
  the consumed items of its journal (`reopen`) before it writes to the instance, so an image that
  does not fit the journal is rejected. The restored ends wait. When replay begins the invocation,
  `start_restored` goes on with the rest of the journal and then with the source.
- A stream in the result that the guest writes, and the future of its outcome, keep the stream in the
  session, how many items the host took, the offset of the last one, and whether the guest gave the
  outcome (`durable_session/output_image.rs`). The restore checks them against the history of the
  stream (`reopen_results`) before it writes to the instance. The consumers of the restored ends
  start after those items (`OutputStart`). When replay begins the invocation,
  `RestoredResult::start` starts the drains, which compare an item that the history already has with
  the one that the guest writes again. When the history has the terminal, for example because the
  reader dropped the stream, the restored end takes no more items.
- A `send` or `receive` stream of a P3 TCP socket, and the future of its result, keep the `Start` of
  the call and the bytes of the last chunk that the guest has not read (`p3/sockets/in_flight.rs`).
  The record names the `Start` and at most the one chunk whose result the guest does not have. The
  connection is lost, as after any reconstruction. The restarted task has no socket: it gives the
  chunks that were recorded after the image, ends a chunk without a terminal as the loss, and
  records `connection-broken` as the result of a call that has none. It writes nothing to the peer.
  The streams between the socket and the task have both ends in the host. They carry the identifier
  of their receive, and any other such stream postpones the image. So does a TCP stream that is being
  closed, that belongs to a custom durable invocation, or whose invocation ended, and so do `connect`
  and a stream that the guest gives to another host function. P2 TCP waits hold the Store on a native
  stack, so no capture runs in them.

`decide_start` reads the head of the update queue and gives one `StartDecision`:

- `PersistStrategy` for a public `Automatic` admission `P` at the head that has no strategy yet.
  The queue filter (`QueueFilter::UnselectedAutomatic`) lets a record pass only when the target is
  newer than the current revision and the record is before every `SnapshotBased` element of the
  queue; `incompatible_before` closes the filter when a live `FailedUpdate` of the same target
  from the same source has `SnapshotFault::Incompatible`. A record that passes gives
  `SnapshotAssistedAutomatic { target, source revision, source start index, snapshot index,
  snapshot revision, filesystem_snapshot }`; no record gives plain `Automatic`, a full replay.
  `create_instance` appends that description as a second `PendingUpdate` with
  `update_attempt_index: Some(P)`, and decides again. The status fold
  (`worker/status/update_queue.rs`) refines the head with that entry instead of adding an update,
  so reconstruction never recomputes the choice.
- `FailHead` for a selected snapshot-assisted head whose source does not hold any more
  (`stale_assisted_head`: the revision or its start index changed, or the target is not newer).
  The start writes the failed update and decides again.
- `Start(StartSelection)` otherwise. `StartSelection.baseline` is one `SelectedBaseline`: the
  record of a snapshot-assisted head (`AssistedPending`), the record of a `SnapshotBased` head
  (`ManualPending`), a periodic record when no update is pending (`Periodic`), the authoritative
  baseline (`AssistedPromoted` or `ManualPromoted`, from `authoritative_snapshot`), or
  `InitialFiles`. A pending plain `Automatic` head uses the authoritative baseline or the initial
  files.

The replay revision of `Periodic` and `AssistedPending` is the revision of the record; for a
snapshot-assisted update that is the source revision. `filesystem_snapshots::plan_start` maps the
baseline to one `StartPlan`: the tree source (`Store(name)`, `InitialFiles`, or `SourceFiles` for
a manual-update record without a name) and the `ReplayBaseline` (the record whose application
snapshot `prepare_instance` loads, the skipped override, the role). The restore and the load come
from that one value, so an application snapshot never loads without the files of the same
record. A record with a name on an executor without filesystem snapshots gives `SnapshotsDisabled`.
`prepare_instance` (`durable_host/mod.rs`) then branches on the pending update:

- `SnapshotBased` — the save hook already ran and the payload is already recorded; the store must
  already be live, and `finalize_pending_snapshot_update` loads it into the new revision. It writes
  `SuccessfulUpdate` only after the load completed.
- `SnapshotAssistedAutomatic` — `try_load_snapshot` loads the application snapshot of the selected
  record `S` into the target, after `materialize` restored its filesystem snapshot. `replay`
  replays the stopped-source tail with the source revision's metadata: the executable metadata,
  `GOLEM_COMPONENT_REVISION`, the config and the initial files. At `ReplayFinished`,
  `prepare_revision_update` (`durable_host/revision_update.rs`) fetches the target metadata and
  applies the initial-file rule from the source to the target, at the update point, as a full
  replay does. Then `SuccessfulUpdate` is written. A later start from the promoted `S` restores
  the same filesystem snapshot and applies the rule at the replayed `SuccessfulUpdate`, in the
  same order.
- `Automatic` — `try_load_snapshot` loads the authoritative baseline, if any, then `replay`
  replays the remaining old history against the new component; success is recorded during that
  replay.
- No pending update — `try_load_snapshot` loads the selected periodic record.

### Bootstrap blocks

Snapshot-assisted recovery refreshes the replay target only while the primary cursor is not live. Once Live is published, new accounting hints belong to live history; extending that cursor would reopen a completed wallet prefix and force a restart. A successful snapshot-only load can therefore record `MemorySizeReconciled` without changing the replay target. Recovery from an older snapshot can reach the same allocation through its replay suffix without emitting that hint; compare guest calls and recovered state separately from these accounting entries.

The core initializer of a component runs during `instantiate`, before `prepare_instance` loads
any snapshot, and its durable calls (clock reads, random seeds, the environment) shape the state
that the snapshot then restores into. The entries of those calls are the *bootstrap block* of the
instantiation; the *bootstrap range* is the region from the first to the last entry the
initializer claimed or appended (hints inside it belong to the main history). Durability is never
suppressed for `instantiate`.

Every restore point names its range, and the status records carry it: `Snapshot.bootstrap` (the
range of the generation that wrote the periodic record), `SuccessfulUpdate.bootstrap` (the
target's own block for a snapshot-based update, the selected record's range for a
snapshot-assisted one), and
`SnapshotAssistedAutomatic.snapshot_bootstrap` in the strategy entry. On these entries `None` means
the initializer made no durable call; the `SuccessfulUpdate` of a plain automatic update always
names `None`.

`ReplayBaseline.bootstrap` (`BootstrapSource`, filled by `plan_start`) decides where the
initializer runs; `ReplayBaseline::initializer_replay` and `attempt_region` turn it into the
cursor choice (`worker/filesystem_snapshots/mod.rs`):

| Source | Baselines | Initializer runs on | Main cursor also skips |
|---|---|---|---|
| `Recorded(range)` | `Periodic`, `AssistedPending` (the selected record's range), `ManualPromoted`, `AssistedPromoted` (also under a plain `Automatic` head) | A `BootstrapTail::Strict` bootstrap cursor over the range; `None` is an empty strict cursor | — (the range lies in the skipped prefix of a periodic record, or in the regions a successful update committed) |
| `Attempt { anchor }` | `ManualPending` (anchor `P`) | A `BootstrapTail::Live` cursor after the anchor: it replays what an interrupted earlier attempt recorded, then appends live | The attempt region `anchor+1..=horizon` |
| `Positional` | `InitialFiles` | The main cursor, in its position | — |

The bootstrap cursor (`ReplayState::new_for_bootstrap`) skips `1..=skip_through` and the deleted
regions; a `Live` cursor also skips what the status skips after its anchor
(`bootstrap_skipped_regions`), so it never replays the block of an earlier update in the queue. It
has no owner wallet, records no replay events (so its `ReplayFinished` never reaches
`replay_application::reserve`), and switches to live locally without publishing the
generation's liveness or touching linear-memory reconciliation. `runtime.rs` installs it with
`enter_bootstrap_phase` around `instantiate` and restores the main cursor with
`finish_bootstrap_phase`, which checks that every recorded call of the block was claimed
(`ensure_bootstrap_consumed`) and records the observed range on `DurableWorkerCtx`. While a
bootstrap cursor is installed, only direct `ReadLocal`/`ReadRemote` calls outside the
permission-card and fork families are admitted, and accessor calls are refused. The rule holds on
the live cursor of a pending manual update too: every later start from the update replays the
block on a strict cursor, which holds no invocation and no owner wallet, so it can return a
recorded result but cannot repair a write or rebuild its pending state. A language runtime's
initializer (Go's, Rust's) reads the environment, the arguments, clocks and random values, and
those calls pass; a core initializer that makes a durable write fails a manual update and makes
periodic records unusable, so its agent recovers by full replay. A refusal or a
divergence is `RawStartError::Replay { diverged: true }`: a periodic record is rejected, a pending
update fails (`UPDATE_REPLAY_FAILED` for a plain automatic one, `UPDATE_SNAPSHOT_INCOMPATIBLE` for
a snapshot-assisted one, a failed update without a code for a manual one), and any other start ends
with the error. No invocation is current during the phase.

A pending snapshot-assisted update replays the source tail after its selected record on the
target. That tail was recorded with the inputs of the record's bootstrap block, so the target's
initializer replays that block strictly and records none of its own; its calls replay recorded
results and run no live authorization. A target whose initializer makes other durable calls fails
with `UPDATE_SNAPSHOT_INCOMPATIBLE`, as a plain automatic update fails when its initializer
diverges from the original revision's block.

The writers: `invocation_loop/snapshots.rs` writes the generation's range into every periodic
`Snapshot`; `finalize_pending_snapshot_update` writes it into the snapshot-based
`SuccessfulUpdate`, and `reserve` the replayed range into the snapshot-assisted one. `reserve` never takes a
`SnapshotBased` update, so no `ReplayFinished` of the main cursor takes a manual update; only
`finalize_pending_snapshot_update` finalizes it.
`status/regions.rs` commits a successful snapshot-based update's `2..=P` with its bootstrap range,
and a successful snapshot-assisted update's `2..=S`, which holds its range, as skipped; a failed
snapshot-based update commits its attempt region `max(P, last_outcome)+1..=F-1`, where
`last_outcome` is the latest outcome that ended a queue element, so the source revision never
replays the target's calls. A snapshot-assisted attempt appends no target entry.
`cut_point::validate_restore_point_ranges` refuses a revert or fork cut that retains a restore
point but not its whole range.

Tests: `tests/durability.rs::automatic_snapshot_every_2nd_invocation` (the initializer seed hash
survives periodic recovery), and in `tests/hot_update/initializer.rs` the
`a_snapshot_based_update_*`, `a_snapshot_assisted_update_*` (among them
`a_snapshot_assisted_update_replays_a_source_tail_that_depends_on_the_initializer_seed`),
`a_restart_right_after_a_snapshot_based_update_recovers_the_target_initializer_state`, `a_failed_snapshot_*_update_keeps_the_source_and_its_initializer_state`,
`an_interrupted_snapshot_based_update_attempt_replays_its_initializer_calls_on_the_next_attempt`,
`a_manual_update_whose_target_initializer_makes_a_write_fails_and_keeps_the_source` and
`a_periodic_snapshot_after_a_snapshot_based_update_recovers_from_that_snapshot` tests, and
`tests/durability.rs::a_periodic_snapshot_whose_bootstrap_block_holds_a_write_is_rejected`.

Every start failure goes through `worker/start_outcome.rs::decide(role, head, RawStartError,
lost_shard)`, one table of problem by column (`Periodic`, `ManualPending`, `ManualPromoted`,
`InitialFiles`, `AutomaticPending`, `AssistedPending`, `AssistedPromoted`). It gives a
`StartAction`: `FailUpdate { entry, reject }` with the entry already built from the paired queue
element (attempt index, the snapshot-assisted details of the head, `snapshot_fault`, and the
details text with its stable code), `SkipPeriodic`, `RejectPeriodic`, `Error`, `Retry` or
`ShardLost`. The sites only perform the action; `on_worker_update_failed` takes the built
entry. After `FailUpdate` the start returns `RetryDecision::Immediate` and the outer loop rebuilds
on the source revision. The details have the form `CODE: text: cause`, and the text says what to
do next (`Code::prefix`), for example request the update again, or use a manual snapshot-based
update. The codes are `pub(crate) const` items of `start_outcome`:

- `UPDATE_SNAPSHOT_UNAVAILABLE`: the store lost the filesystem snapshot (`RestoreClass::Lost`) or
  the application snapshot payload of the selected record of an assisted update
  (`SnapshotFault::Unavailable`, and the record is rejected); with a manual-update text, the store
  lost the filesystem snapshot of a pending manual update.
- `UPDATE_SNAPSHOT_INCOMPATIBLE`: the assisted target could not load `S`, or the tail diverged
  (`SnapshotFault::Incompatible`; `S` is not rejected, and the next request for the same target
  from the same source is a full replay).
- `UPDATE_REPLAY_FAILED`: a plain automatic update (full replay) failed in the load or the replay.
- `UPDATE_NOT_REPLAYABLE`: the update of a never-live agent cannot finish its replay, because it
  needs an effect that the mark refuses (`NeverLiveEffectRefused`) or would continue live before
  its replay ends, for example in a load hook or the core initializer
  (`Interrupted { kind: NeverLive }`); see `is_never_live_refusal`. The failure class is
  `NotReplayable`.
- `UPDATE_RESTORE_NEEDS_FILESYSTEM_SNAPSHOTS`, `UPDATE_SNAPSHOT_RESTORE_FAILED` (also for a full
  local disk, `RestoreClass::DiskFull`): the filesystem snapshot of a pending manual or assisted
  update cannot come back on this executor.
- `UPDATE_TARGET_NOT_FOUND`, `UPDATE_TARGET_REFUSED`: the component service has no target
  revision, or refused it (`ComponentServiceRefused { kind }`). `ComponentServiceUnavailable`
  writes no failed update: the recovery path retries the start.
- `UPDATE_BLOB_STORAGE_REFUSED`: the blob storage refused the executor a read of an initial-file
  source of the target (`FilesystemError::InitialFileRefused`, from `BlobFailure::Refused` of a
  `BlobRefusedError`: an S3 4xx other than 408, 416 and 429 and other than a code that asks for a
  retry, or `PermissionDenied` of the filesystem backend). Two places load the files of a target:
  the update point, and the start of a pending snapshot-based manual update, which replays at the
  target revision (the row `StartProblem::InitialFileRefused`). The start sends a failed load of
  its initial files through the outcome table (`end_failed_start`), as it sends a failed restore.
  The install loads every source before its first change, so the agent runs on its source
  revision. The text names the `BlobRefusal`. A transient blob error (`InitialFileUnavailable`)
  writes no failed update and retries as a recovery. An invalid declaration or a missing or
  corrupt source of the target (`InitialFileFailed`) fails the update without a code. So does an
  install that would seed a file under another file that it seeds, such as `/a` and `/a/b`: the
  file at the upper path leaves no directory for the lower one, so `initial_files::install`
  refuses that plan before any change. Every other
  start loads the files of the revision that the agent runs, also the source restart after a
  failed update: there a refused, invalid, missing or corrupt source fails the agent and its
  waiting invocations with the cause. `InitialFileFailed` does not share the retryable sandbox-I/O
  classification. The guest blob store maps the same refusal to a permanent
  `BlobStoreError::PermissionDenied`.

Before loading a pending target, Worker validates its cached metadata with
`services/component.rs::component_support_error`. Admission uses the same support policy.
An unsupported target fails through `RawStartError::TargetUnsupported(reason)` with
`UPDATE_TARGET_REFUSED`, preserving the reason, attempt index and assisted details without a
snapshot fault or rejection. The current policy rejects WebAssembly threads (shared linear
memory). Admission charges the source revision for an unsupported target, so an oversized
target cannot park the agent before the refusal. After committing the refusal, startup releases
the old memory admission and re-admits the next queued target, or reconstructs the source if no
update remains. This restart does not consume the out-of-memory retry budget.

Component compilation runs in a blocking task. A cancelled join becomes `Interrupted(Restart)`;
a panicked join becomes `Runtime`. `RawStartError::TargetLoad` passes these executor failures
through for every pending update, unlike metadata-fetch failures. Worker converts a passed
target-load `Runtime` to `RecoveryRequired`, so the invocation loop retries with infrastructure
backoff without consuming the invocation retry budget. Interruption keeps its exact kind, and
retirement or a pending terminal interrupt still stops reconstruction. Ordinary parse errors
remain target failures; generic metadata and instantiation errors keep their existing outcomes.

Other tasks whose handles nothing aborts are joined through
`services/shutdown.rs::join_or_park_at_runtime_shutdown`: oplog entry and payload deserialization,
durable call and tool terminal encoding, and the detached stream session index tasks. Only the
shutdown of the runtime cancels such a task, for example during the final status flush sweep, so
a cancelled join parks the caller until the runtime drops it instead of failing it as a storage
error. A panicked join still fails, and a fail-fast read of the primary oplog still panics on a corrupt
entry; an archive read returns `UnreadableOplog` instead.

`worker/filesystem_snapshots.rs::UPDATE_NEEDS_FILESYSTEM_SNAPSHOTS` is the code of a manual update
that cannot take its snapshot on an executor without filesystem snapshots, because the files of the
agent differ from its initial files.

Transient startup failures use `RecoveryRequired`: the durable invocation loop retains its
startup attempt and pending callers, releases its permit, backs off and reconstructs without a
manual resume. This includes transient baseline restores, initial-file downloads, filesystem
reconstruction and component-service unavailability outside an update. A caller can still reach
its own deadline; the first failed start does not complete it. Permanent component errors and
deterministic instantiation errors are not converted into recovery retries. Cleanup failures,
quota suspension, interrupts, shard retirement and ephemeral fail-stop keep their own paths.

Transient causes write no failed update, and the start retries: for every pending column,
`RestoreClass::Transient`, a reconstruction error, a full quota, an interrupted instantiation and
the load's `Retry`; for an assisted head also `RecoveryRequired` and `Interrupted`, so a frozen
assisted head retries with the same `S`; for a plain automatic head also `RecoveryRequired` (a
store failure of the baseline payload). A replay `Interrupted` error that reaches `decide` fails a plain
automatic update with `UPDATE_REPLAY_FAILED`, and `RecoveryRequired` or `Interrupted` fail a
pending manual update. The load of a pending manual update reports its own `ManualLoadResult`: a
failed load and a guest exit (`Exited`) fail the update without a code, and an interrupted load
(`Interrupted(kind)`) passes its interrupt, writes nothing, and leaves the update pending, so the
next start loads the payload again. A plain automatic head whose authoritative baseline does not restore
(`Disabled`, `Restore(Lost | Fixed | DiskFull)`) takes the cell of that baseline: the start fails
with a visible cause and writes no failed update.

The replay of a start with `SnapshotReplayPurpose` other than `None` is speculative:
`PeriodicRecovery` (after a periodic record), `AssistedUpdate` (after the record of a pending
snapshot-assisted update) and `AutomaticUpdate` (the replay for a pending plain automatic update,
from the authoritative baseline or from the start). A trap while such a replay still replays
recorded entries writes no invocation `Error` for the recorded work. An error trap whose fixed
decision retries, such as `OutOfMemory` (`ReacquirePermits`), keeps that retry
(`DurableWorkerCtx::speculative_retry`). Any other error trap ends the replay with its error, and
the start outcome decides: `UPDATE_REPLAY_FAILED` for `AutomaticUpdate`, a divergence or a plain
failure for `AssistedUpdate`, a rejection or a pass-through for `PeriodicRecovery`. An
`Interrupt` trap takes its fixed decision; the replay writes no `Interrupted` entry and no
`FailedUpdate`. During the startup replay the folded status is the status before the restart.
For an idle agent it stays `Idle`, and `worker/lifecycle.rs::interrupt_decision` ignores an API
interrupt (`Attempted interrupting worker which is idle`): nothing reaches the replay, no
`Interrupted` entry and no `FailedUpdate` are written, and the update completes without a resume
(`tests/hot_update/automatic.rs::an_interrupt_during_the_full_replay_of_a_pending_automatic_update_of_an_idle_agent_is_ignored_and_the_update_completes`).
Only a status of `Running`, `Suspended` or `Retrying` lets the interrupt through; then the
invocation loop records the request after the start as at the end of any generation
(`InvocationLoop::record_retry_interrupt_failure`). A lost shard writes nothing, and the new owner
runs the attempt again. The trap path is the same for all three purposes.
The purpose is `None` again when the replay finishes. No retry counter exists. Once
`S` is selected, an attempt never tries another record or a full replay. On success the fold sets
`authoritative_snapshot` to `{ S, SnapshotAssistedAutomatic { filesystem_snapshot } }` and
`component_revision_for_replay` to the source revision. A later start may use a newer periodic
record of the target; when that record is rejected, it falls back to `S`, never to the history
before it. A promoted baseline whose filesystem snapshot is lost, does not restore here or needs
filesystem snapshots on an executor without them, or whose application snapshot does not load,
fails the start with a visible cause; a transient cause retries.

With no pending update, an automatic snapshot load failure or divergent replay suffix rejects the
exact index of that record (`Worker::reject_periodic`, which applies
`SnapshotExclusions::rejecting`) and returns `RetryDecision::Immediate`. The outer loop recreates
the entire Store, component metadata, revision, and plugin context, and selects again: the other
usable record, the authoritative baseline, or a full replay. It never replays pre-migration
history. Only after preparation succeeds, and before readiness is published, does the state actor
merge the rejected indexes with the folded set and keep only current candidates. A changed set is
committed as a `PeriodicSnapshotRejections` hint and folded into `AgentStatusRecord` before the
actor replies. The latest physical hint wins even after a revert; a fork does not adopt the
source's rejections because the hint carries the source's `AgentFingerprint`. The set holds exact
indexes, so a newer record stays selectable.

An automatic snapshot payload-download failure, or a failed restore of its filesystem snapshot,
instead adds the index to the unavailable set of that startup attempt
(`Worker::mark_periodic_unavailable`), so the retry skips the record without rejecting it; a
successful preparation clears the set (`Worker::settle_exclusions_after_prepare`). A manual-update
snapshot cannot be skipped: its load failure is terminal, wrapped as failure to resume while
retaining the underlying cause.

### Runtime images: host resources

A runtime image (`durable_host/runtime_image/`) holds the guest's handle tables, but an `own`
handle of a host-defined resource names an entry of the executor's `ResourceTable`, which a new
instance does not have. At capture, the recipe of each held resource's type
(`runtime_image/recipes.rs::recipes`) records it; at restore, it recreates the resource in the
state that a full replay of the oplog up to the image leaves it in. A recipe reuses the replay
reconstruction of its type and adds no behaviour of its own:

- A connected P2 TCP socket comes back `Lost`, with the stand-in streams that a replayed
  `finish-connect` pushes. A stream whose operation failed before the image, live or in replay,
  comes back failed (`OpenTcpStream::failed`), so its next operation reports `closed`, as the
  stand-in that replay leaves after the recorded failure does. Sockets are rebuilt from their
  `SocketEntry` with the options the guest set; nothing connects or binds again.
- A file stream comes back on its file at its offset; a preopen is matched by guest path and
  access, an opened descriptor by its path, kind and access, and a pollable is subscribed again
  on the recreated resource (a timer at the same guest-clock deadline).
- A quota token comes back pending through `restore_quota_token`, with its `QuotaTokenId`, as
  replay keeps every token. Every live quota call records the credit that it leaves, so the
  live credit is the credit that replay gives. A reservation names its token by the table rep
  of the `reserve` call (`ReservationEntry::token_rep`), so a capture declines when that slot
  no longer holds the same token.
- A span, an invocation context and an RPC client record their spans as the agent's invocation
  context holds them (attributes, and whether the context holds each span, with its trace
  origin); the restore puts those spans back, so handles share them and the next RPC call finds
  its connection span's origin. A finished span stays out of the context.
- An RPC client of a durable agent comes back as `reconstruct_wasm_rpc_resource` rebuilds it.
  Oplog readers and agent listings keep the position their recorded batches left.
- A scope-card handle is recorded once the cleanup after its invocation's drain has retired it
  (the export's return only cuts off the lent authority). A live custom durable invocation, a
  custom invocation context and a scope-card handle that is not retired yet decline.
- Key-value and blob storage values come back without a live authorization permit, as replay
  rebuilds them; a key-value cache future is recorded only after the guest took its result. An
  RDBMS connection comes back from its pool key without a pool, a closed transaction from its
  pool key, ID, begin index and selected terminal, so a second commit or rollback fails as on a
  live agent (an open one declines), and a result stream as the lost stream
  that replay makes, whose reads report `resource-lost`. A waiting `execute` or `query` runs its recorded
  statement again, so the database can run it twice, as after a crash without an image. A waiting read
  of a result stream reports `resource-lost` (`rdbms/run_again.rs`).
- A Postgres lazy value that its record would change (`RdbmsType::record_keeps`) declines the capture.
- A Postgres lazy value shares its children's table entries with the handles that its `get`
  gave the guest. `Recipe::record_among` gets a `CaptureScope` with the representations that
  the image's handles hold: a held child is a dependency of its parent, and an unheld child is
  inside the parent's record. Each record claims its unheld children in the scope once per
  capture, so a second claim (an unheld child of two parents) declines without a scan of the
  other trees, because a restore cannot give both parents one entry. A tree that names a dropped
  child declines too. Before recreation, a restore calls `Recipe::check_displaced` for every
  handle that the core initializer holds; the Postgres recipes check that the initializer's tree
  names no dropped child, because the discard of that tree would delete an entry whose slot a
  recreated resource took. A failed check is a miss.
- HTTP fields keep their entries and whether they are mutable; request options keep their
  timeouts. A response from `client.send` comes back as the replay of the send makes it: the
  recorded head with a placeholder body and the open response state (span, request head, send
  `Start`), so the first body read resends the recorded request. Its send span goes back into the
  invocation context through the span chain helpers of the Golem API recipes. A request, which
  always holds the guest's body stream, declines.
- A websocket comes back as the replay placeholder registered with its connect request and the
  connect's `Start` (kept for live connects too), so its first use follows the reconstruction
  policy; a terminal connection keeps its error. A waiting receive runs again on the placeholder, so
  it reports the lost session or connects again, as in a full replay. Its timeout starts again. The
  recipe accepts one owner of the connection for each waiting call that borrows the handle
  (`CaptureScope::waiting_calls`), and declines for any other. A send, a close and a connect run
  in a task of the Store, which postpones the image. A durable stream reader or writer is its
  recorded request with the selected revision, checked against its resource identity. A tool RPC
  is remade for the current owner and checked against the recorded owner.
- Tool attachment endpoints, a running tool call, the entity-store-only underlying tool
  resources and schema value stream handles decline.
- Every host resource enters the table through `PushResource::push_resource` (or
  `push_child_resource`), which takes only a `HostResource`; an entry that no guest holds a handle
  of goes through `push_internal`, which takes only an `InternalResource`. The markers are
  sealed: the one `resource_list!` in `runtime_image/resources.rs` implements them for the listed
  types and registers the recipe modules, a unit test checks the listed host types one to one
  against `recipes()`, and `clippy.toml` forbids `ResourceTable::push` and `push_child`. A new
  resource type therefore needs a recipe before it can be pushed.

A payload holds no representation. A record names the resources it refers to (the socket of a
stream, the stream of a pollable) only in `depends`, by their capture-time representations, and
`recreate` gets their new representations in that order. A restore checks the records against
the image's own host handles one to one, by (sub)instance, handle, representation and type, and
checks the number and the types of each record's dependencies (`Recipe::dependencies`) before
anything is recreated; Wasmtime's `push_child` checks only that a parent exists, so a pollable
attached to a parent of another type would trap at its first poll. Recreation runs in dependency
order, and a failure deletes what it recreated, children first. The handles that the core
initializer opened and the restored tables no longer hold are deleted children first too
(`recipes::discard_displaced`); a `discard` that fails keeps the resource and its executor state,
and the restore fails instead of leaking it.

A resource that replay does not rebuild the same way declines the capture, so no image is taken
that interval: a descriptor whose path names another object now, a non-UTF-8 path, a directory
listing that holds a failed entry, an error that is not a filesystem or a TCP stream error, and a
stream or pollable of a type that has no recipe yet. Tests: `tests/runtime_image_recipes/`
(records of recreated resources against replayed ones, and socket getters),
`tests/runtime_images.rs::{a_restart_restores_the_wasi_resources_an_agent_keeps_from_its_runtime_image,
a_second_restart_restores_tcp_streams_that_already_failed}`.

### Filesystem snapshots

`filesystem` groups the low-level volume, sandbox and host-directory modules as siblings. Their
shared helpers are `filesystem::errors`, `filesystem::blocking` and the private `path_removal` module.
Agent lifecycle, pressure recovery and snapshot policy remain outside this group.

Executor startup creates `.scratch` and `.initial-files` through
`services/agent_filesystem/executor_directories/mod.rs`. The generic `filesystem::host_directories` module owns
their filesystem operations and does not know about sandbox provisioning or filesystem-specific
quotas. Executor setup first opens and validates `filesystem::volume::FilesystemVolume`, then creates
the host directories and constructs sandbox provisioning on that shared volume.
On executor shutdown, `AgentFilesystems::track_shutdown` joins invocation loops and snapshot-store shutdown before
`AgentFilesystems::shut_down` removes both directories. The file loader stops new loads and drains
entered downloads and outstanding source leases before removing its cache. `Drop` remains a
best-effort cleanup safety net. That fallback is synchronous: without explicit shutdown, dropping
the last cache lease after its loader can remove the cache directory on the caller's thread.

Filesystem creation and source loads use `services/work_admission` registrations. Closing admission
refuses a new operation immediately and waits for existing registrations without holding a lock.
Source leases retain their registration, so a multi-file load interrupted by shutdown fails its
next source request as `InitialFileLoadFailure::Unavailable` instead of deadlocking behind its
own earlier lease. In-process executor `release()` waits for tracked shutdown cleanup as well as
the service graph. `shutdown_and_wait_for_invocation_loops()` keeps the invocation-drain timeout
separate from its tracked-cleanup grace. Only a successful return proves both completed. It does
not drop the service graph or release its root lock. A fixed-root replacement
must not start while old cleanup still owns the XFS lock or can remove its directories. A failed
invocation drain disables fallback removal of both host directories and retains their temporary
parent on disk. Production drain and cleanup share the existing shutdown grace, not a new budget.
Bootstrap owns a cancellation guard until it returns `RunDetails`. `bootstrap::epoch_ticker::EpochTicker`
owns its thread from creation, before snapshot binding or service construction can fail. Every
drop stops and joins that thread. An ordinary bootstrap error cancels only this executor's token
and waits up to `SHUTDOWN_GRACE` for tracked cleanup. It never shuts down the caller's join set,
which can also contain other services. A timeout logs that resources may still be held and returns
the original error. Neither that error nor cancellation of the bootstrap future is a completed
cleanup receipt. The cancellation guard exists for abandoned futures; normal error paths must
signal before awaiting their bounded cleanup.
Both failed bootstrap and process termination use `Shutdown::cancel_and_wait_for_tracked` for
the cancel, bounded wait and warning. The caller still owns termination of its server join set.

`filesystem::volume` owns shared storage roots, capacity observations, native cloning and XFS project
allocation and quota operations. Its XFS and APFS implementations do not construct sandboxes.
`filesystem::sandbox` owns one capability-confined tree, its handles, provisioning and verified
deletion, and seed/copy orchestration. XFS quotas account and limit allocation; root capabilities
confine path access. Physical pressure recovery observes the volume without accessing a sandbox.
Sandbox, volume and host-directory errors embed `filesystem::errors::OperationContext`. It owns
the operation, optional path and typed `OperationFailure`, plus their construction, formatting
and cause access. It carries no domain classification, cleanup flag or error-selection policy.
The domains own those decisions. Pressure validation returns its own configuration error. At service binding,
`FilesystemSetupError` keeps that cause distinct from storage failures; filesystem and active-agent
constructors use explicit `Result<_, FilesystemSetupError>` contracts. Task errors retain
`BlockingTaskError`; they do not acquire an invented I/O kind. Conversion to sandbox errors retains
these facts without classifying a storage failure as a sandbox escape. A primary host-directory
discard or preflight stale-probe removal is not a cleanup failure. Only the owning cleanup path
applies that flag. Volume probes, executor directory setup and sandbox creation
rollback retain both diagnostics when the operation and its cleanup fail, with the actual cleanup
failure's classification. A failed rollback deletion always sets `cleanup_failed`, even if the
lower-level error was unflagged. Worker startup then retains its cleanup obligation instead of
treating the result only as a creation error. Task failures have no I/O kind and remain terminal.

Plain construction uses `OperationContext` and `From` rather than domain constructor forwarders.
The sandbox I/O factory remains because it classifies capability escapes. `filesystem::errors::CleanupFailure<E>`
shares the flag, original-error chain and formatting without choosing when a domain marks cleanup.
Its type parameter preserves original error types. Conversions consume the chain and map its
original errors; they do not detach them through a mutator. Debug output uses the stored context
and chain directly.

Native cloning uses source-first arguments. APFS `clone_file_at` creates a directory entry;
XFS `clone_file_contents` fills an already-open target. The XFS project-aware operation keeps
the same source and target order. Tree-copy dispatch calls these operations without aliases or
argument-swapping wrappers.

`AgentFilesystemSnapshots::bind` requires a volume that makes copy-on-write copies. Production
uses Linux 5.8 or later with XFS and reflink, through `ManagedXfs` or `ReflinkXfs`. Local development
and tests on macOS use `Apfs`. Project quotas are not required for snapshots. `Temporary` and
`Directory` make byte copies, so binding `Enabled` on them fails at startup. The volume reports
`copies_on_write`; the snapshot service owns this rule.

`seed` and `copy_contents` make copy-on-write copies on XFS or `Apfs`, and byte copies on other
storage. `Apfs` makes the root as `Directory` does, then probes a file clone with `fclonefileat`
under it. A failed clone prevents startup. There is no filesystem type check, exclusive root lock
or volume identity check. Both case-sensitive and case-insensitive APFS volumes use `Conservative`
filename coordination. An entry edit waits for conflicting operations in the same parent directory;
two observations can run together. macOS keeps its native filename spelling, case sensitivity and
lookup behavior. Users do not normalize names. Case sensitivity does not prove byte-exact lookup,
because both APFS variants alias Unicode normalization forms. No special volume, disk image or
privilege is required. The mode logs that it is for local development and tests only.

On macOS, the shared `seed` path for `Apfs`, `Directory` and `Temporary` explicitly uses plain
native `fsync` for each seeded regular file, rather than `File::sync_all` for each file. The
directory scopes attempt the required namespace `fsync` calls before the final batch flush.
Each fresh macOS filesystem has one precreated, unlinked regular `seed_flusher` owned by
`NativeRoot`. Seed admission pins the root and `seed_flusher` atomically. Batch completion
attempts ordinary `fsync` on `seed_flusher`, ordinary `fsync` on the root, then `F_FULLFSYNC`
on `seed_flusher`. This includes empty, symlink-only and directory-only batches, and batches
that fail early. The finalizers attempt every required submission and keep the first error.
In unwind-capable builds, later required finalizers also run after a panic. The original panic
or an earlier error retains priority. Production panic-abort profiles do not run unwind cleanup.

`seed_flusher` creates no per-batch directory entry, so batch completion does not change the
root's modification time or require a writable root. A pathname replacement cannot redirect
the admitted descriptors. A setup or admission failure before pinning them has no admitted
`seed_flusher` to flush.

This policy applies only to macOS seed synchronization. Native cloning and byte copying are
unchanged. Linux seed synchronization and explicit guest flush operations keep their existing
behavior. XFS remains the validated, supported production copy-on-write path. Initial-file
installation still calls `seed` once per file. A seed batch does not combine separate install
operations. The policy does not guarantee seed, snapshot capture, blob upload or worker recovery
time. See
[macOS seed synchronization](../../../golem-worker-executor/worker-executor-walkthrough.html#macos-seed-synchronization)
for the internal policy.

`Apfs` states `AgentAccounting::Unaccounted`, as `ReflinkXfs` does. All disk limits resolve to
`Unlimited`; the mode has no project quotas or per-agent usage reports, and filesystem metering
is refused at startup. It reads volume space with `fstatvfs`, so startup capacity checks, capture
admission and write pressure recovery apply. APFS volumes in one container share free bytes,
so byte targets are approximate. Object counts are synthetic and very large, so object targets
always pass. `Temporary` and `Directory` do not use this pressure recovery.

On macOS, the local `golem server run` command defaults to `Apfs` at `<data_dir>/agents`.
Filesystem snapshots are enabled by default for this native macOS local server. Other server
defaults disable them. Set `filesystem_snapshots.enabled = true` or
`GOLEM__FILESYSTEM_SNAPSHOTS__ENABLED=true` to enable them elsewhere. The
`--agent-filesystem-root` option changes the default root. The filesystem settings are part of
the server configuration, as `advanced.worker_executor.filesystem_storage` and
`filesystem_snapshots` in the `--config` file or in the
`GOLEM_ADVANCED__WORKER_EXECUTOR__FILESYSTEM_STORAGE__*` and `GOLEM__FILESYSTEM_SNAPSHOTS__*` environment variables, and `cli/golem/src/config/mod.rs` applies the platform
defaults as the lowest layer above the defaults. To choose `Directory` or `Temporary`, explicitly set
`filesystem_snapshots.enabled = false`. An agent still needs a snapshotting
policy. With snapshots enabled and no configured `repository_key`, the local server generates a 64-byte repository key
and stores its 128 hex characters in `<data_dir>/filesystem-snapshots.repository-key`, with permissions
`0600` on Unix. Later starts use the retained repository key. A configured key takes precedence.
Without one, a corrupt retained repository key prevents startup and is not replaced. The snapshot
store uses the executor's blob storage, which the local server keeps at `<data_dir>/blobs`. There
is no separate snapshot destination.
See `docs/src/content/next/operate/filesystem_snapshots.mdx` for the local setup and
`reference/testing-patterns.md` for the native APFS checks.

With `filesystem_snapshots` set to `Enabled`, a snapshot record also names a filesystem snapshot
(`services/agent_filesystem_snapshots`). The snapshots belong to one agent incarnation: they are
keyed by `AgentSnapshots::agent(agent, fingerprint)`, and a fork target uses its stage id as its
fingerprint. `invocation_loop.rs::take_guest_snapshot` calls one function,
`worker/filesystem_snapshots.rs::periodic_snapshot`, which asks the service for admission, runs
the guest snapshot hook (`snapshot_guest`), captures the tree (`agent_filesystem::capture`), appends the
`Snapshot` entry, commits, and gives the capture to an upload job. The record has no name when the
tree holds only the initial files of the agent; the worker slot (`SnapshotSlot`) then keeps the
mark of that tree with no name. When the tree did not change since the last confirmed snapshot
that a start would select now, the record reuses its name and the confirmation comes with it
(`Snapshot` then `SnapshotConfirmed`); the record before it, which has its own application
snapshot, becomes the fallback. When the tree did not change since a record without a name that a start would select
now, the record has no name again: no store call, no confirmation, and no check of the
declarations and directories. A manual update uploads its filesystem snapshot before it writes `PendingUpdate`
(`worker/filesystem_snapshots.rs::update_snapshot`). When a
periodic upload of the agent runs, the update first stops the deletes that the running job makes
after its save (`retention_stop`, a child of the job's stop); the job still ends its save and its
confirmation. The update then waits until the job is gone or an admission can replace it, and asks
again; another refusal fails the update. The admission and the slot takes of its upload end
`confirmation_wait` after `admit_update` started, with `SaveRunning` or `NoSlot`; a run of the
upload that started before then runs to its end. A terminal interrupt ends that wait, or the upload
of the update, and fails the update; after a lost shard it writes nothing, and the update stays
pending for the new owner (`interrupted_update`). `SavedUpdate::delete_older_snapshots` runs after
`PendingUpdate` commits, and keeps every name that the status uses
(`snapshot_selection::names_in_use`: the two start candidates, the successful and the pending
updates, manual and snapshot-assisted, and the authoritative snapshot-assisted baseline);
`retained_update_snapshots` limits only the other update snapshots. Periodic retention keeps the
same names, so the filesystem snapshot of every successful snapshot-assisted update stays while
its `SuccessfulUpdate` is live, whatever its age.

An admission replaces a periodic job that has not decided and whose store call still holds the
save mark of the agent, when the call waits for its next run after a failed run, or waits for or
checks writes that can still land (`RunPhase::WaitingForLateWrites`, which the store reports through
`RunSlots::waiting_for_late_writes`). The new job starts at once. The replaced call runs on as a
tail: it keeps the busy count of the agent, starts no run and no write, never confirms
(`run_job` checks `ticket.replaced()`), and its capture is discarded after the call returns. A clean
successful save is never replaced, and neither is a job whose call has returned. A periodic
admission never waits.

`filesystem_snapshot/mod.rs` holds the store contract and `create_store` factory.
`agent_snapshots`, `snapshot_name`, `errors` and `run_admission` hold the shared caller vocabulary.
`operation_drain` tracks store-local operation cohorts by incarnation, not queued jobs.
Its `OperationLease` stays alive through retained tasks. `drain_before` establishes the
`delete_all` cutoff before admission and links each old cohort to its successor, so a later drain
still waits for earlier work when the first drain's caller drops.

The two store backends live in `filesystem_snapshot/backend/in_memory` and `backend/rustic`.
The in-memory backend remains available only for tests and `test-utils`.
`backend/rustic/mod.rs` owns the concrete rustic backend, construction, shutdown and operation
routing. Operations are free functions with explicit dependencies. `operation::Operation::new`
borrows the lease and a named `Resources` input without acquiring a tracker token or capturing
a runtime. `Resources` is explicit borrowed wiring rather than a store reference or store trait.
The operation's fields are private. Its agent comes only from that lease, and `files`
accepts no separate agent. Accessors expose the key, clock and priority; task and backend methods
own registration. `BackendRun` keeps an untransferred backend before its cancellation guard in
field order. Transferring the backend into a blocking task retains no extra backend owner.
Its private backend `Option` records the one-way transfer, not an optional run mode.
`Operation::cleanup_tasks` creates one `CleanupTasks` owner for the shutdown registration, tracker,
runtime and incarnation lease. It spawns directly through the tracker. Registration still precedes
the shutdown check, and runtime capture follows it.
`tracked_tasks::check_local_path` counts read-only local checks through store shutdown, not
incarnation drainage. These two lifetimes are distinct.
`Operation::read_existing` opens and reads a repository in one tracked blocking task. It uses the
caller's backend and starts no run or retry. Save keeps its cancellation link, per-run tracker and
late-write recorders in its own setup order. `SaveRun` owns backup inputs across missing-index
retries; `SaveSettlement` owns the outcome and recorders while late writes settle.
`run_outcome` defines one `RunResult` for all operations: `Result<Ran<_>, Ended>`. An `Err` is the
only run failure path. An `Ok` holds an answer or settlement; settlement returns the same result
shape. `call_execution::CallDriver` drives runs and settlement, identified by `CallMethod`.
`clock` provides the wall clock and a shared monotonic helper. The prune metric uses
`std::time::Instant::now()` directly, so paused test clocks do not change its elapsed time.
`retry` owns the delay calculation used by the driver and the feature-gated test limiters.
`blob_io` is the single blob-call policy;
`blob_backend` bridges blocking rustic calls to it. `save`, `restore`, `snapshot_catalog`,
`snapshot_deletion` and `repository_namespace` own their operations. Save and restore also own
their operation-specific failure classification, settings and rustic options. `store_policy`
constructs `SaveSettings`, `RestoreSettings` and `PruneSettings` through matching factory methods.
Restore owns its reader-thread count by value. Restore and deletion inputs hold their own
test observations; the generic operation resources do not depend on restore hooks.
`pruning` owns its defaults, options, eligibility criteria, durable records, claims
and timing. `tracked_tasks` retains the runtime supplied by each operation.
Direct repository pruning is private in production; shared race fixtures use the test-only
`pruning::test_support::prune_repository` entry.
Tests and single-consumer fixtures live beside their owners. The `test_support` modules hold
shared fixtures; shared prune inputs and timing constants live in `pruning/test_support`. The shared contract cases in
`filesystem_snapshot/tests.rs` register for both adapters and own their counting limiter. They
use independent tree fixtures and own their `one_file` and `files_and_bytes` helpers.
The rustic shared fixtures have one fixture-tree builder, one default key and one 10-second limit.
The rustic root tests cover cross-operation races, shutdown and contract registration.
`filesystem_snapshot/time_zone_tests.rs` checks the executor image.

`StoreCalls` is the only owner of the store. The store takes a slot of its caller's limiter
(`RunSlots`, `max_concurrent_uploads` for the uploads and deletes) for each run of a call, and
holds none while it waits. A storage call gets a few tries in its run; after them the run ends,
and the store runs the operation again after a wait. `save` answers `Saved`, `NameInUse`,
`Source` (the save could not read the tree), `Failed` or `Stopped`, and checks its own name
itself. A write whose try was sent and failed in a
way that can still land is recorded; the call answers only after that write has landed or can no
longer land, one storage call deadline after its try. A save run ends by cancelling its run token
and giving its slot back; then it waits until rustic's threads release its blob files (a per-run
`TaskTracker`), reads its records, and waits for its late writes. Only a lost shard,
`BoundPassed` and a shutdown cancel a save run; a job stop and `delete_all_snapshots` leave it to
end as a tail. The discard of the capture and the confirmation hold no slot. A start waits only
for a job that has started saving (it got its first slot) and has not decided.

The deletes of the clean-up queue wait for the busy count of the agent to reach 0: a revert's
names, `delete_all_snapshots` and the stale-member deletes. The queue keeps one clean-up state for
each incarnation (`Names`, or `All`, which replaces pending names), and a fixed pool of
`max_concurrent_uploads` workers takes ready agents from a ready queue. Its bounds are 65,536
pending entries, 786,432 pending names, and `max_pending_deletes_per_agent` names for each agent; a
request past a bound is counted as a leaked clean-up. The bound of one agent applies only to the
names of a revert: retention deletes directly, and a delete of all snapshots carries no names. A
revert's names come newest first, so on a large revert the bound keeps the newest names and
refuses the oldest, which count retention or the delete of the agent removes later. At the bound
of the agents with pending work, a delete of all snapshots evicts the oldest waiting revert names
of another agent, counted as a leaked clean-up, and is itself refused only when no names are left
to evict. Retention and the superseded delete call the
store directly; they run after their own job's save answered. Two runs of saves of one agent never
run at the same time: a save call starts a run only while it holds the save mark of the agent. A
save call whose periodic job an admission replaced while the call only waited for its late writes
runs on as a tail that starts no run and no write, and the next save of the agent runs beside
it. The metrics are
`golem_filesystem_snapshot_cleanups_pending`, `golem_filesystem_snapshot_copy_seconds`,
`golem_filesystem_snapshot_delete_seconds` and `golem_filesystem_snapshot_prune_seconds`. `upload_now` answers `Stopped` after a lost
shard, a shutdown or `delete_all_snapshots`, unless the save had already finished; ephemeral
agents make no store call.

The upload job uploads the snapshot (`job.rs::upload`), then asks the worker for a confirmation
(`Worker::confirm_as`, with the pure `worker/filesystem_snapshots.rs::owner_gate`). The worker
appends `SnapshotConfirmed` only while the instance that took the snapshot runs, in one status job
that checks that the record is still the status candidate. Otherwise the answer is `Deferred`, and the snapshot stays in the
store. `Superseded` (an update or a revert replaced the record) deletes it (`delete_superseded`); `Confirmed`
deletes the older snapshots of its kind (`delete_older_snapshots`). A stop never waits for
an upload. A shutdown ends a job also during its deletes, and so does a call of
`AgentFilesystemSnapshots::delete_all_snapshots` for the agent of the job; a manual update of the
agent ends its deletes, and so does a revert, whose `RevertHold` (`begin_revert`) stops the deletes
of the jobs of the agent until the revert ends.

The next start confirms instead (`Worker::confirm_filesystem_snapshot_before_start`, called from
`WaitingWorker::new` before it takes permits, with `AgentFilesystemSnapshots::prepare_start` for
the wait and the store check). When the start would select the last record if it were confirmed,
it waits for an upload of that record on this executor, for at most
`confirmation_wait`. Then it asks the store once whether the snapshot is whole, for at most what is
left of `confirmation_wait`, or for at most `store_check_limit` when it did not wait. When the store
holds it, the start appends `SnapshotConfirmed` as the owner of the agent. A terminal interrupt ends
the wait. A start that finds no whole snapshot falls back to the previous usable record.

A loaded agent that restarts in place for an automatic update waits the same way before it ends
its generation, so that the strategy can select the newest record. The invocation loop asks
`Worker::upload_before_an_update` only when the final decision is `RetryDecision::Immediate`; a
`Delayed` retry does not wait. It gives a name when the head of the queue is an automatic update
without a strategy and the newest record that the update would select once confirmed is not
confirmed (`snapshot_selection::upload_before_an_automatic_update`). Then
`Worker::confirm_filesystem_snapshot_before_an_update` calls `prepare_start` for that name: it
waits for the upload for at most `confirmation_wait` and asks the store, or asks the store once
for at most `store_check_limit` when no upload runs. When the store holds the whole snapshot, the
running generation appends `SnapshotConfirmed` (`Confirmer::Running`). The wait ends at
`confirmation_wait`, at a terminal interrupt such as a lost shard, at a stop of the worker, which
closes its command channel (a revert and a delete stop it), or at a requested retirement of the
owner (`InvocationLoop::confirm_filesystem_snapshot_before_an_update`). The loop keeps the
commands that arrive during the wait for the next generation. The unload deadline of the restart
moves by the time of the wait, so the wait does not use it up.

Each filesystem restore run clears its destination first, even when the root is empty. Windows validates the opened root's canonical local-drive path before enumeration through that same retained handle; UNC and mapped network roots are unsupported. The walker pins ancestor directories against renames and deletes files, links and emptied directories by handle without clearing shared read-only attributes. It checks opened reparse tags and accepts only symbolic links and mount points. An unsupported root or unknown tag is a permanent restore failure. Windows snapshot restore sets times before read-only permissions. Capture does this for directories; regular files set times through their open handles. The initial-file loader persists its cache file before setting it read-only and syncing it, while the cache entry remains locked, so the first lease is read-only too.

`create_instance` restores the tree of the selected baseline. `StartFilesystem::load_and_plan`
plans the baseline with `plan_start` and makes its restore, and `StartFilesystem::materialize`
applies it to the new filesystem through `materialize_baseline`: the filesystem snapshot of a
named record, or the initial files of the replay revision for a record without a name. The
replay plan is selected before the filesystem is built. A
manual-update record without a name restores the initial files of the source revision when they
are all read-only, and then applies the initial files of the target revision.

A capture leaves out initial-file bytes only when every stored path component has the declaration's
exact spelling. Native alias lookup is not that proof. An APFS file or parent renamed to a Unicode
or case alias stays in the tree under its stored spelling; its declared path is not in `left_out`.
The check retains sorted, boxed names for each relevant parent within one fenced operation.
A separate positive byte-exact lookup proof avoids that name listing on validated XFS parents.
Canonical coordination labels alone are not a lookup proof.

An application snapshot is used only when the files of the agent can come back with it. With
`filesystem_snapshots` disabled, the admission answers `InitialFilesOnly`, and the snapshot checks
the tree in place of the capture (`agent_filesystem::check_initial_files`): the same fence and
the same rule as a capture, with no host directory, copy or store call. The tree holds only
initial files when each declaration is a read-only initial file that is untouched and has a single
name, every stored path component has the declaration's exact spelling, no entity-provisioned file exists, no call set a chosen modification time, and the tree
holds nothing else; a read-write initial file counts as a change. A rename or hard link of any
file, or a given time that the agent sets, counts as a change; a time that Golem puts back from a
recorded stat does not. A tree of initial files gives a record without a name. Any other tree,
or a check that cannot decide (a file call that stays open, a sandbox error), gives no periodic
record, so a start uses an older usable record or replays the whole oplog. A snapshot-based manual
update then fails as a failed update, and the agent stays on its revision: changed files give
`UPDATE_NEEDS_FILESYSTEM_SNAPSHOTS`, and a failed check gives the details "failed to check the
agent filesystem for the update: <cause>", with no code (`UPDATE_CHECK_FAILED` is only the name of
the Rust constant). A periodic boundary that writes no record waits one period before the next attempt
(`invocation_loop/snapshots.rs::snapshot_baseline_timestamp`). A periodic snapshot is needed only
when an invocation that can change the state, not a `read_only` method, finished after the
automatic record that a start would select (`invocation_loop/snapshots.rs::state_changed_since_snapshot`,
`snapshot_selection::periodic_snapshot_holding_state`), so an idle agent writes no record. A record
whose upload failed or that a start rejected does not count, so the next period takes the snapshot
again. The
Store records the index of that `AgentInvocationFinished` entry for replayed and live invocations
alike (`DurableWorkerCtx::last_state_change`), so a change replayed after a restart still takes its
pending snapshot. A save hook must not write files of the
agent: a boundary that writes no record is not replayed. A start from the initial files of the
source revision of a manual update counts as an install, not a restore of saved times
(`RestoreTree::gives_saved_times`), so the check after it can still find a tree of initial files.

A failed periodic save writes no snapshot record. The executor logs `Periodic snapshot save function failed; restarting worker to recover the store` with `agent_id` and a fixed `error_kind`: `guest_error` or `invocation_error`. This warning contains no guest error text or stderr. The agent's event stream carries the detailed error and retained stderr at Warn level with the `save-snapshot` context; reading that stream requires `AgentVerb::View`. If stderr evicts its invocation start from the bounded event history, the `save-snapshot` agent event still carries the most recent retained stderr. The restart reuses the event history, but the error of its snapshot load, also when the load starts during replay, ends at that load's invocation start and carries none of the save's error or stderr. `snapshot_guest_for_periodic` returns `RetryDecision::Immediate` through `BreakInnerLoop`: the outer loop discards the Store and reconstructs the agent from its usable baseline and oplog. The warning does not change this recovery decision.

The guest `save` returns `result<snapshot, string>`. An `err(message)` deliberately declines: warn with the agent and message and increment the label-free `golem_agent_snapshot_declined_total`. An automatic decline writes no snapshot, keeps the instance and any older usable snapshot, and retries at the next due point. Traps and host errors still request immediate reconstruction on the automatic path. A manual decline writes one `FailedUpdate` containing the message and keeps the source revision. Automatic updates select an existing snapshot or full replay; they do not call the source save hook. Tests: `declined_snapshots_continue_until_the_next_due_point`, `manual_update_declined_snapshot_fails_once_and_keeps_the_source_running`, and `automatic_update_replays_when_declines_leave_no_snapshot`.

A failed save of a manual update writes `FailedUpdate`, except after a lost shard, and the agent
stays on its source revision and on its instance: a deterministic trap, a guest error or an exit
in the save hook would repeat on a new instance. The one failure that restarts the agent is a save
that runs out of memory (`AgentError::OutOfMemory`). After it the next save on the same instance
traps at once with `deadlock detected: event loop cannot make further progress`, so
`snapshot_guest_for_update` leaves the inner loop with `RetryDecision::ReacquirePermits`, as after
an out-of-memory invocation, and the next request of the update saves on a new instance with new
memory permits. A pending interrupt still decides how the loop stops. Tests:
`tests/hot_update/manual.rs::a_manual_update_after_a_save_hook_ran_out_of_memory_succeeds` and
`a_manual_update_whose_save_hook_threw_keeps_the_instance`.

`SnapshotBoundaryConditions` lists what blocks taking a snapshot: replaying,
snapshotting already, in-flight live host call, and open registered tool
attachments. Attachment producers, consumers, guest stdin-closure watchers and pending output
regeneration need the history that a snapshot would skip. Internal observers alone do not block
a snapshot. Automatic snapshots are revision-scoped and ignored once the revision changes.

Resetting a cursor is not recreating an instance: component metadata, revision and plugin context
come from instance creation. When history or provenance changes, go through the outer loop.

A revert may cross a completed manual snapshot-based update only when its cut is before that
update's `PendingUpdate`, so both the pending record and its `SuccessfulUpdate` are deleted
together. Assisted automatic updates follow automatic-update semantics instead: deleting a
successful or failed outcome while retaining `P` leaves the same frozen request pending and
retryable. A cut retaining assisted `U` retains promoted `S`; removing `U` removes only that
promotion contribution. A pending update without an outcome may be either retained or removed
entirely; when retained, its component and required snapshot payload are included in preflight.
Revert
validation reconstructs skip provenance: removing a migration
baseline must not remove earlier operator `Revert` regions, and the resulting mask is
also used to detect durable constructs spanning the cut. Before committing, the executor verifies
that the restored component, retained manual snapshot payload, replay metadata and initial files
are available. This is input preflight, not speculative replay; a later replay failure does not
undo the committed `Revert`. After the `Revert` entry commits, the revert deletes the filesystem
snapshot names of the dropped region that no live record outside it uses
(`reverted_snapshot_names`, `RevertHold::delete_snapshots`). A refused commit deletes nothing.

Guest `revert-agent` resolves a count-based target only after its call resolves as new work,
before authorization and `Start`. The permission resource is the resolved oplog index, and the
request records the resolved cut. Incomplete repair reuses that request rather than resolving
the count against newer target history. The count skips the regions that earlier `Revert`
entries dropped, both when the cut is resolved and when `append_revert` recomputes it from the
stopped oplog; a revert whose recomputed cut differs from the resolved one is stale. A dispatch
of a resolution that an earlier dispatch already applied (the last `Revert` drops everything
after the resolved cut, and no invocation that was queued after it has started) succeeds without
writing, so a repaired or retried revert reports the revert it applied. An invocation that the
revert left pending and that started after it does not make the dispatch stale. Resolution failures use the same
immutable rejected-call path as permission refusals: `Start.denial` freezes the error and `End`
returns it. Recovery of either a completed failure or a rejected `Start` without `End` never
resolves the target again or dispatches the revert.

Filesystem metadata has one deliberately deterministic exception to ordinary durable host-call
recording. P2/P3 `stat` and `stat-at` of Golem's file at the exact path of a **read-only** component
or pinned entity-activation initial file still execute the sandbox stat, but clear access and
modification timestamps and return without an oplog `Start`/`End`. Type, size, and link count
therefore come from the reconstructed filesystem, while the only volatile fields are removed. The
agent can delete or rename a read-only initial file and put its own file at the path, so the check
reads the object that the stat reads: it passes only when that object is a regular file without
write bits whose content equals the declaration (the file that an install recorded passes without a
read of its content, through the same `InstalledFile` identity and `initial_file_match` that the
initial-file rule uses). The answer depends only on the tree and the declarations, so a replay
chooses the same oplog shape. Mutable paths, aliases, a deleted initial file, and a file of the
agent at the path retain the ordinary `ReadLocal` durable path. An unexpected failure of the check,
or of the stat of an object classified as immutable, traps the invocation so a retry cannot choose
a different oplog shape. The host-call observation counter is still incremented on the successful
fast path. The check lives in `services/agent_filesystem/lifecycle/mod.rs::is_immutable_initial_file`;
the P2/P3 adapters live in `wasi_filesystem/{p2/types.rs,p3/mod.rs}`.

Filesystem permission decisions have a track in the oplog. Every protected P2/P3 filesystem import
records its permission decision in a normal durable call (`ReadLocal`), allowed or denied, so replay
returns the recorded decision and never checks a policy. Most imports record a separate
`filesystem::permissions::check` call before their effect; its request holds the verbs and the
guest paths, and its response is `Ok(())` or `Err(reason)`. A recorded denial returns
`not-permitted`. `stat`/`stat-at` (P2 and P3) check inside their own durable call and record a
denial as their `not-permitted` result; their immutable initial-file fast path records a separate
check. P3 `write-via-stream` and `append-via-stream` record the decision in their admission call
(`admit_stream_write`). The live check (`live_permission_decision`,
`start_authorized_access`) runs after the call resolves as new, before the call writes its
`Start`. A denied check records the denial in its `Start` (`start_live_denied`, or
`AccessClaimOptions::denial` in `run_deniable_filesystem_access`), so recovery of an incomplete
denied `Start` completes it with the same denied response and the protected effect does not run.
An incomplete `Start` without a denial was allowed, so its repair completes it as allowed without a
new check. A new check in the replay tail has no recorded `Start`, so the call switches to live and
checks the policy before appending its `Start`. P3 imports that await before their check reserve their invocation id first
(`reserve_invocation_id_before_await`). Test:
`tests/scope_cards.rs::denied_filesystem_imports_are_recorded_and_replayed_after_restart`.

RDBMS operations authorize through the `permission_check` of `start_access_with_options`
(`rdbms/access.rs`); the SQL targets are computed outside the Store, and the denial is recorded on
the `Start` with the `RDBMS permission denied` wording.
Their denial builders record the same query-execution failure for all database engines.
SQL authorization analyzes the statement first and checks every extracted table target. A denied
table check never falls back. Only unsupported analysis checks the explicit `rdbms` verb
`unanalyzed` on `database(name)`. Default agent cards, table wildcards and wildcard verbs do not
grant this capability; the operator-authorized oplog-processor path does not bypass this check.
Connections resolve and cache their database identity on first live authorization; their
transactions share that resident cache. The cache holds no authority decisions or mutable SQL
namespace state. Completed replay does not resolve it.
Explicit executable expressions must belong to the supported analysis subset, including inside
the separately parsed partial-index conflict predicate. Trusted PostgreSQL dispatch receives
catalog qualifications in executable SQL. Analyzed unqualified physical relations execute in
`public`, not native `search_path`: reads, writes, created tables, index target tables and
foreign-key references use the same namespace for authorization and execution. Explicit schemas
remain explicit; PostgreSQL `RENAME` destinations stay in the source schema. CTE references,
aliases, columns and comments remain unchanged. Temporary `CREATE TABLE` is unsupported analysis
and requires explicit `unanalyzed` authority. No session `SET` changes implement this contract.
Unquoted PostgreSQL relation-modifier `ONLY` in SELECT/UPDATE/DELETE fails closed and requires
explicit `unanalyzed`; supported `LOCK TABLE ONLY` retains ordinary grants. Bare built-in
`DEFAULT CURRENT_TIMESTAMP` works with ordinary grants alongside supported `now()`, not every
timestamp routine or form.
Approved `pg_catalog.to_regclass` accepts one unnamed string literal or built-in Text placeholder,
without computed arguments or aggregate/window forms. Unqualified calls receive `pg_catalog.`.
The lookup shares regclass namespace normalization and parameter checks. It returns a relation
identity or NULL, not rows, and adds no table target. Table reads and writes in the same statement
keep their ordinary checks; relation metadata and the trusted session namespace are not isolated.
Approved regclass/UUID cast and to_regclass placeholders require actual built-in text values. Approved regclass
string literals normalize one-part relation names offline into safely escaped `E'public.name'`
literals; explicitly schema-qualified literals remain unchanged. Keep these casts constant to
preserve PostgreSQL early OID binding, stored constraints after table renames and index predicate
immutability. Only built-in Text placeholders use trusted runtime `pg_catalog.regexp_match` to
detect dots outside double quotes, then `pg_catalog.format('public.%s', input)` to prefix one-part
names. Offline literals use the same quote/dot boundary rule. Both follow PostgreSQL's leading-quote
rule: a double quote starts quoting only at the beginning of a name part. Explicit multi-part input remains
unchanged. Preserve native regclass spelling, including unquoted `migration-log`, rather than
enforce SQL identifier grammar. Both forms preserve
quoted case and explicit schemas. Original bound parameters and durable request SQL remain unchanged.
Both offline literals and bound Text normalization use exactly PostgreSQL scanner whitespace:
ASCII space, tab, LF, CR, vertical tab and form feed, not Unicode trim or locale `[:space:]`.
Unicode whitespace stays part of an unquoted name.
Unsupported analysis executes the unchanged original without deterministic namespace rewriting,
only under an admitted `unanalyzed` grant. Ordinary supported migrations keep ordinary grants.
PostgreSQL guest dispatch does not populate SQLx's statement cache, whose SQL-only key would
otherwise permit reuse of an earlier custom source type. This sacrifices guest statement reuse.
SQLx metadata queries do not pass through the analyzer; catalog qualifications of guest SQL do
not secure driver queries. The session namespace remains administrator-trusted, including
`search_path` and protection against shadow built-in types or routines. Golem does not enforce a
safe `search_path`.
Approved expressions do not establish transitive table isolation: implicit
behavior of authorized objects and trusted types, including ordinary operators on custom
parameter or column types, remains the database administrator's responsibility.
`replay_or_persist_failure` restores a recorded denial before considering resource loss: an
incomplete denied call remains denied; an admitted incomplete call still reports transaction or
stream loss without repeating its database effect.

P2 TCP `start-connect` records its decision in the same way, in a
`sockets::tcp::permissions::check-connect` call (the request holds the remote address). A recorded
denial returns `access-denied`, and its replay does not connect. A denial is recorded in the check
`Start`, so the recovery of an incomplete denied check does not connect either. Test:
`tests/scope_cards.rs::p2_tcp_connect_denial_is_recorded_and_does_not_reach_the_backend_on_replay`.

P2 UDP records explicit remote-address permission decisions in
`sockets::udp::permissions::check`, for stream creation and addressed datagram batches. Its
request holds the addresses; replay returns the recorded decision without consulting current
permissions. Connected sends without an explicit address retain their stream's admission.

The socket address policy (`durable_host/sockets/policy.rs`) is shared by P2 and P3. Before any
grant check, `SocketPolicy::target` refuses cloud metadata and link-local destinations, and the
executor's gRPC and HTTP ports and `agent_sockets.refused_ports` on loopback, unspecified and this
host's own addresses. Operator authorization does not bypass it. Otherwise the target is a
`NetworkResourcePattern::SocketAddress`: a grant with a wildcard host matches it only for an
`AddressClass::Public` address that is not an address of this host (D28, `this_host`), while
denials with a wildcard host still cover every address, and a denial of an IPv4 host covers the
NAT64, 6to4 and IPv4-compatible forms that embed it. HTTP and WebSocket targets keep plain host
matching and refuse IPv6 hosts. A refusal is recorded as the
call's denial, like a grant denial (the P2 check call, or the `Start` of the P3 connect or send), so
replay returns it. The Wasmtime `socket_addr_check`
backstop refuses TCP listen, binds other than port 0 or loopback, and the refused destinations,
from its arguments and the configuration only. The executor binds its gRPC and HTTP listeners
before it creates any agent, so the configuration holds the bound ports. Tests:
`tests/scope_cards/socket_policy.rs`.

**Hostname links.** Each Store keeps a `ResolvedNames` index
(`durable_host/sockets/resolved_names.rs`) that links the addresses of its completed P2 and P3
address lookups to the looked-up hostname. The permission target of a connect or outgoing datagram
carries the hostnames linked to its address, so an exact hostname grant such as `db.test` reaches
the addresses that a lookup of `db.test` returned, also internal ones. A wildcard hostname grant
reaches only public addresses that are not this host's own (`this_host`) through a link (D28), and a denial still matches linked hostnames.
The index holds at most 1024 links (`MAX_RESOLVED_NAME_LINKS`) and evicts the least recently
linked one. Only lookups that replay returns again link: lookups in snapshotting mode and the
physical calls of a custom durable invocation do not. A P2 lookup links when its call returns, a
P3 lookup when its completion reaches the guest (its `CompletionDelivered` marker): the DNS call
sets a deferred link that the delivery observer's `Delivered` branch adds, so a P3 completion that
the guest discards, also after the host call returned it, links nothing. The oplog is never
scanned for the links: the status fold keeps them in `AgentStatusRecord::resolved_names`
(`worker/status/resolved_names.rs`), with the same bound and LRU order. It folds a lookup's
`Start`, its `End` and its delivery marker by `Start` index, opens a `golem:network/dns` query only
for A and AAAA records (an answer holds only the queried type), loads external lookup payloads
before the fold as it does for `StreamSession` records (the revert fold too), and leaves out
entity bodies, observational calls
and history that no replay runs (`RegionFold::unreplayed`: deleted history and failed update
attempts; a `Revert` or `FailedUpdate` over folded history refolds the status from the
start). The index uses `im` collections, so a status clone shares it. The status cache keeps the
links in their own `resolved-names` field and the lookups and entity scopes that the fold still
follows in `followed-lookups`; each is written only when it changes, so a call that links nothing
does not rewrite the links. The primary Store starts with the folded links at construction and links only the lookups
whose link point it records itself (a live `End`, or a `CompletionDelivered` marker that it
appends): every replayed lookup, also one that a bootstrap cursor replays, is in the folded links
already, and linking it again would refresh its LRU position. So every path that continues live,
also an accessor or incomplete call that resolves against history, reads the links of the whole
history, and replayed connects return the decision recorded in their `Start`. A snapshot-based
update keeps the links of the history before its `PendingUpdate`, which the agent ran, and its
target initializer's lookups link after them. A tool entity Store keeps its own index, starts
empty, and links on replay too. The lookup itself is
checked against `dns_target(name)`, a request-only `NetworkResourcePattern::Lookup` that a grant of
the host matches whatever ports it names, so `db.internal:5432` allows the lookup and only port 5432
for the connect. A grant of only `*` with ports, such as `*:443`, names no host and allows no
lookup. A denial covers a lookup only when it covers every port that a connect can use (1 to 65535).

**DNS record lookups.** `golem:network/dns` (`durable_host/sockets/dns.rs`) queries one record
type of one name (A, AAAA, CNAME, MX, NS, PTR, SRV, TXT, CAA, SOA, NAPTR) with `hickory-resolver`
and returns the typed records with their TTLs. Each query is one `ReadRemote` call
(`golem::network::dns::resolve`) with the same `dns_target(name)` check and DNS retry
classification as an address lookup: only `temporary-resolver-failure` retries; negative answers
(`name-not-found`, `no-data`), refusals and denials are recorded and replay. The resolver uses
`agent_sockets.dns_servers`, else the system resolver configuration, never reads the hosts file
and has no cache, so every live guest query is one upstream query. With agent sockets disabled a
lookup fails with `permanent-resolver-failure`. The A and AAAA records of an answer link to the
queried name in `ResolvedNames` as a P3 address lookup does: when the answer reaches the guest. Live
and on replay the lookup builds a hook from the answer that the delivery observer runs only as
`Delivered`, the status fold links the records at the call's `CompletionDelivered` marker, and a discarded or
undelivered answer links nothing. Tests: `tests/scope_cards/dns_records.rs`.

Filesystem permission failures carry their cause. `FilesystemStorageError::io` tags the synthetic
capability escape refusal as `SandboxEscape`; P2/P3 return `access`, or EACCES, and keep the
filesystem generation valid. Other `PermissionDenied` failures are terminal. The lifecycle can
return `not-permitted` without invalidation when a failed writable open rechecks a read-only regular
file, or a hard link fails with `PermissionDenied` or `AlreadyExists` and rechecks a directory at the
source without following the final symlink. The hard-link recheck holds the namespace edit lease, so a
coordinated replacement cannot change the source during classification. A terminal failure of that
recheck invalidates the generation through `classify_query_error`. A missing source, a non-directory
source or a nonterminal recheck failure leaves the original link error in control. A failed cleanup
prevents either policy recheck from replacing the storage failure. A failed writable-open recheck or
an object that does not establish its guest-policy refusal leaves the original permission failure
terminal. These rechecks use the current object and do not identify the object
that caused the native denial. See `services/agent_filesystem/lifecycle/mod.rs` and the permission
failure table in the executor walkthrough.

## Concurrency and guest completion delivery

Recorded async events reach the guest only at a blocked wait, at most one event per block,
live and replay alike. Native stream items and terminals (including producer cancellation),
timers, accessor completions and tool results share `RuntimeStore::await_guest_blocked` in the
consuming Store; an entity body uses its own Store, not the owner's. A tool result reaches the
guest through `golem::tool::internal::await-invoke-results` (`tool/execution.rs::observe_tool_invoke_plans`),
a guest-facing durable call that the host records around the result await; it is not a WIT import. Its `CompletionDelivered` marker records
the guest's receipt; the entity terminal records only how the body ended. The gate consumes one unconsumed
`DriverBlocked` edge, promoted only after the outer driver returns Pending. A delivery that
becomes ready after the guest blocked consumes that already-published edge immediately.
Waking the waiting host future invalidates the blocked generation, so checking the current
blocked level would deadlock. Non-blocking waitable polls and yields admit no recorded events.
A busy guest must ask through recorded synchronous host calls. Host-side takes and direct
non-accessor host returns do not use this gate. Native guest write completions are not
instrumented by this rule. Every bash script has a time limit and blocks with recorded
`wait-for(0)` every 1024 yields so a computing script can observe its stop request or time limit.

Before the blocked-wait gate, a replayed native read waits for every earlier retained Start of
its invocation, including host-internal descendants, to be claimed or adopted as replay-inert;
reserving an import's ordinal alone does not release the read.

A block during a synchronous call releases only that call's own work. An import that its guest
caller lowered synchronously (every P2 call, P3 `read-directory`, any import a guest keeps sync)
holds the whole instance until it returns, yet the host still sees blocked polls while it awaits.
Wasmtime reports such a block with `RuntimeObservation::ImportHoldsCaller`; the runtime activity
records it (`holds_caller`) and `GuestBlocks` numbers every blocked poll, remembering the imports
that held the last one and the last block that no import held. `await_guest_blocked` takes a
`GuestBlockWaiter`: `Input` (a completion of another call, a stream observation, an invocation
start through `next_guest_block`) uses only a free block; `Import(activity)` (the import's own
filesystem effect and the delivery of its own result) may also use a block that this import holds.
Without this rule, live could release B's completion during A's synchronous call; B receives it
only after A's call returns, so the oplog records the receipt, not the release, and replay waits for
both at once and hangs. Unit test
`a_block_that_a_synchronous_call_holds_releases_only_the_call_s_own_work`; integration test
`non_serial::a_synchronous_listing_beside_async_effects_replays_after_a_restart`.

`Accessor` host calls run concurrently inside one `Store`; direct `&mut self` calls retain
the Store while awaiting (`concurrent/mod.rs`). P2 wall-clock reads and monotonic `now` remain
exclusive because concurrent bindings cannot run during synchronous core initialization.
Fresh clock/random value reads in the primary Store skip live wallet synchronization: their
results require no permissions, and waiting for an accessor holding `card_event_boundary_lock`
would retain the Store that accessor needs. The explicit allowlist is in `call_coordinator.rs`;
`ReadLocal` alone does not imply permission independence. Snapshotting, retained recorded Starts,
entity Stores and replay still use the ordinary boundary. An automatic-update latch prevents
the exemption until update success is committed, including after the pending description is taken.
Clock-only execution does not guarantee pending card-transfer progress. Permission-sensitive calls
still synchronize. Replay-transition/cleanup lock contention is not eliminated by this exemption.
WebSocket connect/send/close use accessor bindings so their asynchronous work releases the Store.
All three also have an async guest ABI. They capture invocation attribution and activity before spawning retained Store work. Dropping the guest observer does not cancel the effect or its durable outcome; deferred completion records delivery or discard at the guest boundary. Connect owns the socket and pool permit until delivery; an abandoned result releases both without inserting a guest resource. Resource construction precedes the completion marker at the original accessor terminal. Send and close capture a stable connection owner before yielding, including reconstruction metadata, so a dropped guest handle and a reused table slot cannot redirect retained work. Completed replay restores a Replay handle without opening a socket; incomplete repair retains the original Start and rechecks authority. Reconstruction policies and receive cancellation remain unchanged.
WebSocket drop only removes local state and does not await boundary work.
Concurrent completions may finish in any host order, but the guest observes
them in exactly one order per run, and that order is recorded by the `CompletionDelivered` markers.
`ReplayDeliveryBarrier` transfers the cursor gate so replay releases each completion at its
recorded boundary. `supersede_prior_completion_delivery` hard-errors if an observer is still armed:
delivery must be the tail operation of a host function. Tests: `tests/concurrent_delivery_order.rs`
(bare Wasmtime: guest initiation order is stable across re-execution while host completion order
is not — the properties replay relies on), `replay_state` unit tests
`switch_to_live_wakes_parked_awaiter_as_incomplete`, `await_natural_tail_end_returns_once_tail_drains`.

P3 TCP `send` and `receive` record their one-shot stream acquisition before creating the guest-facing handles. The acquisition's `CompletionDelivery` stays deferred while the host starts the send call or spawns the receive task. `CompletionDelivery::continue_with` suppresses the token if this setup returns a host error, including while constructing handles for an acquisition error; cancelling the setup still drops the armed token and records a discard. Only a successful final host return arms its terminal observer, including when acquisition failed. Replay restores the recorded taken flag before building the handles, then delivers at that same boundary. The built-in `node:net` regressions `builtin_node_tcp_connects_with_agent_sockets_and_replays` and `builtin_node_tcp_is_denied_without_agent_sockets_and_replays` check successful traffic with sockets enabled, denial with sockets disabled, and completed tool replay without reconnecting in both cases.

P3 TCP `send` is a `DurableDemandStream`, like `receive`. The host owns the reader of the guest stream (`DurableTcpSendConsumer`): each non-empty guest write, up to 64 KiB, is one demand. The durable task records it as one `send-chunk` child whose response is the write's result and the byte count the native sink accepted, never the bytes, and replies only after the child `End`, so the guest observes exactly the recorded count. The `send` parent `Start` is committed before the first byte. The parent waits for the next write at a safe park point (`TailActivity::park`), so an open send with nothing in flight leaves the agent idle and a pooled connection does not hold its invocation. Only a parent that started live in this Store owns a native sink; on replay the recorded children answer the writes, and the first write without a recorded child, or a child left incomplete by a crash, completes with `connection-broken`, closes the guest stream, and is never written. Closing the guest writer shuts the native write side down and records the parent terminal last. Tests: `p3_tcp_completed_conversation_replays_without_contacting_the_peer`, `p3_tcp_send_kept_across_invocations_is_lost_after_replay`, `p3_tcp_send_open_at_a_crash_refuses_live_writes` in `socket_replay.rs`.

The `send` and `receive` imports take the native stream (`TcpSendSink::take`, `TcpReceiveSource::take`) while they still hold the socket borrow, before they spawn the durable task: the guest may drop the socket as soon as the import returns, and the native stream owns the connection from then on. Only a live Store takes it, and the task discards it unless its parent starts live. Tests: `p3_tcp_send_survives_dropping_the_socket`, `p3_tcp_receive_survives_dropping_the_socket`.

The send task writes each chunk to the native `TcpSendStream` itself (`poll_write`, exposed by the Wasmtime fork). One write takes a prefix of the chunk or nothing, so the child records exactly what the kernel took. Each demand carries a cancel signal: a guest `cancel-write`, or dropping the writer, stops a write that has not taken a byte, and its child records `Ok(0)`. The guest's write then reports `Cancelled`, released at the child's delivery marker like any other chunk, so a peer that stops reading cannot hold a cancel. A recorded zero count for a write the guest did not cancel is a determinism error. Test: `p3_tcp_send_cancels_a_write_the_peer_holds_back`.

Every P3 TCP `send-chunk` and `receive-chunk` child records its guest delivery (`CompletionDelivered`, or `CompletionDiscarded` when the guest dropped the stream first), like the P3 HTTP body children: `DurableDemandStream` always uses deferred child delivery. Replay releases each chunk result at its recorded boundary, at most one per blocked wait, so the order of chunk completions against other guest-visible calls (a JS event loop's idle `wait-for`, tool output writes) is the recorded one. A discarded chunk ends its stream as if the guest had closed the writer or dropped the reader. Test: `builtin_node_tcp_send_parks_between_writes_and_replays`, whose Node body interleaves reads, writes and idle waits.

For p3 HTTP sends, `TerminalConsumption::NotDelivered` is a positive guest
cancellation/abandonment signal. Store teardown and observer supersession suppress it. The send's
span-only cleanup appends a live `SpanClosed` hint when the send terminal did not already close
the span. Replay performs resident cleanup without claiming or waiting for a cleanup operation.
Network execution, call drop policy, terminals, and non-span cancellation retain their own
owners; collecting a response does not create a second durable call.

Spawned tasks may park across invocation settlement at guest-driven waits, passive markerless
replay-tail waits after durable finalization, or a destructor's passive wait for sibling history.
Cursor operations and recorded-marker waits stay active (`tail_work.rs`). A missing destructor
terminal can repair only after the natural replay-to-live transition, and only once the loop runs
an invocation that the recorded history did not close (`ReplayState::await_unclosed_invocation`).
The invocation the loop runs does not count once the recorded history closed it (its
`AgentInvocationSettled` or the next `AgentInvocationStarted` is recorded), nor after its live
`AgentInvocationSettled` or its settled-path terminal, recorded or replayed
(`close_loop_invocation`): a destructor that reaches the natural tail while recovery still drains
or completes such an invocation parks again. Recovery then returns before the parked Store task
resumes; the repair runs after a subsequent invocation's `AgentInvocationStarted`. The task
restores activity before effects or terminal recording. It keeps the attribution of the
invocation that spawned it, and its activity counts as agent-level work, because that invocation
settled: it holds only idle, never the settlement of the invocation that runs. The original Start
retains the effect's identity. The repair terminal lies after the running invocation's
`AgentInvocationStarted` and, through the serial gate, before the next one's.
Test: `completed_invocation_cache_drops_repair_inside_next_invocation`.

A replayed websocket handle is reconstructed per handle while concurrent accessor calls race to
use it. `connect` on replay installs an Arc-owned connection with `WebSocketConnectionState::Replay(Arc<Mutex<()>>)` — the
per-handle reconnect gate — and every `send`/`receive`/`receive-with-timeout`/`close` on that
handle goes through `ensure_websocket_connection_live_access` in
`durable_host/websocket/client.rs`.
The helper takes the gate (racing the wait against the interrupt signal via `wait_or_interrupt`),
re-reads the entry *while still holding it* (`classify_reconnect_entry`), and only a call that
still sees its own gate in the entry applies the policy. With an explicit
`reconnect-automatically`, it proceeds to take one pool permit, run the handshake, and
publish `Live` under the owner's short state mutex, re-verified against the current entry. A queued peer
therefore re-reads the entry instead of independently reconnecting: a `Live` entry published by
the leader means it uses that entry and takes no permit, and a `Terminal` entry fails with the
recorded error. Each call retains the owner independently of its guest resource borrow. Cancelling the guest future can release that borrow while retained send/close work still queues or reconnects. Dropping the handle removes only the table entry; the retained owner keeps its own socket and gate until its operations finish. A fresh Store after reconstruction discards resident work. A call holding the gate can only ever see its own replay incarnation in the owner, so a
different incarnation is the `InconsistentReplayGate` invariant violation, never a reconnect. A
failed handshake publishes its terminal through the same re-verified window
(`mark_websocket_reconnect_failure_terminal`): it only terminally closes the handle when the
entry still carries the same replay incarnation the failed attempt gated on, so a replayed
response that terminally closed the handle, or a concurrent call's live publication, owns the
entry's outcome and is never superseded. Without the gate, two accessors can each snapshot
`Replay`, each acquire a pool permit, and the leader's published `Live` connection then retains
the only permit while the follower waits on the pool forever; the gate bounds reconnection to one
in-flight attempt per handle without changing pool capacity or timeouts. An unpublished
`LiveWebSocketConnection` is dropped, releasing the permit and socket it held. Gate and pool waits
race against interruption, so a reconnecting peer never blocks suspension or explicit
interruption. Tests:
`tests/websocket.rs::websocket_reconnect_concurrent_receives_complete_after_reconstruction`,
`websocket_reconnect_coordination_{admits_one_accessor_reconnect,after_executor_restart,with_spare_pool_permits,is_per_handle}`,
`websocket_reconnect_coordination_is_interruptible_{while_pending_on_pool_permit,while_pending_on_handshake}`,
`websocket_reconnect_{direct_send_is_interruptible_and_continues,direct_close_reconnects_and_terminalizes}`,
`websocket_reconnect_failure_publishes_terminal_outcome`,
`websocket_closed_connection_stays_terminal_after_replay`.

The third optional WIT `connect` parameter is `option<reconstruction-policy>`. Absence selects
`report-connection-loss`, which publishes terminal `SessionLost` at the first live access to a
reconstructed successful handle, without a pool permit or handshake. Only an explicit
`reconnect-automatically` opens a replacement connection. Recorded
send, receive, timeout, error, and close outcomes replay unchanged under either policy. Suspension,
restart, and crash all use this reconstruction path; the option does not change ordinary live
disconnect retry behavior. Live `close` on the lost handle reports loss without reconnecting;
resource drop releases it locally. Loss does not prove an earlier send never reached the peer.

An `End` result alone does not override an unfinished durable scope. Nonresumable operations
report typed loss at their live boundary; they do not rewind neighboring effects.

RDBMS stream `get-columns` returns `result<list<db-column>, error>` and `get-next` returns
`result<option<list<db-row>>, error>`. Only successful `none` is EOF. Recorded accessor outcomes
replay unchanged; an irrecoverable transaction or stream reports typed loss when execution reaches
its live boundary. Explicitly open a new transaction and reconcile uncertain external outcomes;
do not silently rerun the old transaction. Storage unavailability remains infrastructure recovery,
not a business loss result.

Guests that need protocol initialization should supervise session generations: one scope per
generation, reader started before initialization writer acquisition, reader failure observed or
raced during all writes, old generation cancelled and joined before explicit connect and
initialization of the next. Never forward the old writer's pending traffic automatically.
Rust takes `Option<golem_rust::websocket::WebSocketReconstructionPolicy>` and reports
`WebSocketError::SessionLost`. TypeScript uses `ConnectOptions.reconstructionPolicy` and
`WebsocketError.tag === "session-lost"`. Effect's `Websocket.isSessionLost` checks structural
`SocketError` / `SocketReadError` or `SocketWriteError` tags and the plain payloadless
`{ _tag: "SessionLost" }` in `reason.cause`. Explicit Effect writer close propagates loss and
fails the reader deferred with the same error; the scope finalizer remains best-effort.

### Filesystem effects in recorded order

The invocations and tool bodies of one agent share its filesystem (entity Stores attach to the
owner's generation), and replay applies every effect again on the real files, so the order of
effects is a guest input. Each effect of a file operation and each delivery of a file stream result
to the guest is an *ordering point* of the operation's permission-check `Start` (the anchor),
numbered from 0 in the order the operation reaches them, and recorded by the hint
`FilesystemOrderingPoint { anchor, point }`. No file data is recorded.

- **The primitive.** `DurableWorkerCtx::filesystem_order(release).run(anchor, point, history,
  effect)` (`durable_host/filesystem.rs`). `EffectHistory::Live`: wait for the release (a guest
  block for an accessor call, `EffectRelease::AtGuestBlock`; nothing for a Store-holding call,
  `EffectRelease::InStoreHoldingCall`), take the generation's effect lock
  (`FilesystemGenerationHandle::effect_order`), enqueue the marker and run the effect as an owned
  task that waits for the append and releases the lock when the effect ends, so a P2 caller that
  holds the Store cannot deadlock live. `EffectHistory::Recorded`: wait for the release, then for
  the marker at the cursor head (`ReplayState::await_filesystem_ordering_point`, which returns a
  `ReplayDeliveryBarrier` acknowledged by the host, not the guest); the task takes the lock, runs
  the effect and acknowledges the barrier. A marker missing at the natural replay tail continues
  live. `EffectHistory::Unpersisted` (snapshot work) takes the lock only.
  `FilesystemOrder::delivery` is the same for a delivery point: live, a guest block, then the
  marker; replay, the marker at the head, then a guest block, then the release.
- **Cursor rules.** The recovery scan indexes visible markers by (anchor, point); duplicates are
  corruption. A marker is never auto-skipped: at the head it is reserved for its anchor's owner, so
  no positional reader or other owner takes or passes it. A marker whose anchor lies in a deleted
  region or a completed custom subtree is inert.
- **P3 single operations** (`run_ordered_effect`, `wasi_filesystem/p3/access.rs`): the permission
  check, its `End`, the ordering point with the effect, then `CompletionDelivered`. The effect sits
  between the `End` and the delivery marker so that replay, which waits for the marker first,
  cannot deadlock. A check that the descriptor has the right kind runs inside the effect, after the
  permission check, so a denied guest always gets `NotPermitted`.
- **P2 operations** (`P2Permit`, `wasi_filesystem/p2/types.rs`): the check returns a permit whose
  effects run at points of its `Start` without a guest block. P2 file streams run each read, skip
  and write in the host call that asks for it; their pollables are ready at once and do no effect.
- **P3 streams** (`StreamOrder`): each chunk read or write is an effect at the next point of the
  open call's `Start`, and its delivery (the read chunk, the write acknowledgement) is the point
  after it, released at a block that no import holds, because the stream runs in a Store task. The
  first read chunk is the open call's own effect and reaches the guest with the call's return.
- **Stat** results are recorded in full (`SerializableFileStat`): replay never stats a local file
  that another invocation may have changed.
- **Unordered:** `sync`, `sync-data`, `advise`, `get-flags`, `get-type`, `is-same-object`, a
  descriptor drop and the stat of an immutable initial file; none reads state that another
  invocation can change. File effects inside a completed custom invocation body are not executed
  again.

Tests: `non_serial::overlapping_filesystem_effects_replay_in_their_recorded_order`,
`preview2_stream_reads_beside_async_effects_replay_after_a_restart`,
`preview3_stream_reads_and_writes_replay_in_their_recorded_order`,
`a_recovered_invocation_keeps_writing_through_its_open_file_streams`, and the
constructed-oplog units in `replay_state`.

### File locks between Stores

WASI has no file locks, so an embedded database in two Stores of one agent (the agent and a tool
body, or two tool bodies) would corrupt a shared file. `golem:file-lock/locks` gives them locks
that the Golem SQLite VFS in the rusqlite fork (`sqlite3/golem/golem_vfs.c`) takes where SQLite
takes an operating-system lock: acquire at the first SHARED lock of a file, release at the last
unlock. Inside one Store the VFS keeps SQLite's own lock levels, as the unix VFS does between
threads, so a second connection of the same Store gets `SQLITE_BUSY` at once.

- **The table.** `OwnerFileLocks` (`worker/file_locks.rs`) in `OwnerExecution`: one exclusive
  lock per normalized path, granted in arrival order. A request whose wait would close a cycle of
  Stores that each wait for a lock another one holds gets `Cycle` at once. Only lock waits form
  such cycles: a lock wait is a synchronous import, so the waiting Store runs no guest code.
- **The call.** `acquire` is a `ReadLocal` accessor call (`durable_host/file_lock.rs`). Live, it
  waits in the table up to `file_lock_wait_timeout` and records `Granted`, `Cycle` or `Timeout`;
  replay returns the recorded result without waiting. A grant then makes the Store a holder in
  both cases (`FileLockHolder::restore`), so a recovered Store holds what its history holds and a
  live repair of an incomplete acquire waits for it. `release` records nothing.
- **Lifetime.** A Store's `FileLockHolder` releases its locks when it is dropped, and
  `dispose_trapped_guest_resources` drops it when a trapped body's Store is destroyed while its
  `Ctx` is retained. A Store that holds a lock is not at a snapshot boundary
  (`SnapshotBoundaryBlocker::HeldFileLock`).

Tests: `tool_streaming::file_locks`, and the units in `worker::file_locks`.

### RDBMS concurrency

Every `golem:rdbms` function except the `get` methods of `lazy-db-value` and
`lazy-db-column-type` is an `async func`, implemented as an
accessor import using the shared durable async helpers (`durable_host/rdbms/access.rs`, `ops.rs`).

- **Overlap.** Pool calls on one connection handle may overlap. There is no issue-order guarantee for overlapping operations and no host FIFO. The adapters' existing locks serialize transaction connection and cursor access. Resource identity checks remain in place.
- **Dispatch and cancellation.** Dispatched database work remains Store-owned through its `End`, even if the guest discards the future. Cancellation before dispatch uses the shared helpers. Cancellation does not promise to withdraw driver-blocked SQL after dispatch, and one operation does not persist another operation's cancellation before its own effect.
- **Streams.** PostgreSQL and MySQL transaction cursors retain the physical SQLx connection until exhaustion or drop. Their existing cursor mutex and `OnceCell` remain. Read or drop such a stream before awaiting another statement on that transaction from the same task. On Ignite, another statement may run between `get-next` calls. Connection-level streams do not block other pool calls on the connection handle.
- **Transaction terminals.** A sticky closer selection before the first await gives one commit, rollback or drop operation protocol ownership. Duplicate terminal calls receive a typed refusal after selection. SQLx closes application statement admission under its existing connection lock during precommit or pre-rollback preparation; native finalization is still permitted. No application statement runs after closure. There is no active-operation counter or child-`End` drain: a transaction terminal may record before an already-executed child statement's `End`. Replay resolves each call by its own `Start`.
- **Recovery.** Resource-loss handling and transaction protocol/status recovery are unchanged. Removing host ordering does not reopen lost streams or transactions or repeat completed effects.

## Streaming invocations

A streaming RPC is an ordinary durable RPC whose method carries input or output streams
(`remote_method_uses_streams`, `wasm_rpc/mod.rs`). Preserve these contracts:

- **Acceptance and preparation have different owners.** Method acceptance commits Pending and
  schema-independent Attached together. Attached owns session identity, expiry, authority and
  transport correspondence. Selected start commits registrations, topology, Prepared and Started
  against that existing Pending before publishing bindings and Ready. Queued resumes use existing
  attachment epochs; slots wait for preparation. Same-origin observers validate retained authority
  and receive acceptance before readiness, including a failure before Prepared. Acquire producer
  admission before session then instance exclusion; retain exclusion through commit, not through
  publication waits or foreign activation. External tools keep descriptor-based preparation.
- **Two owner-relative journals are authoritative, nothing else.** A producer records
  `StreamRegistered`/`StreamItems`/`StreamTerminal` in its own oplog. Its persisted
  `LocalStreamId` is the registration oplog index, not a globally meaningful handle. Every
  cross-record source is explicit `StreamRecordReference::{Local, Foreign}`; a received handle
  remains `Foreign` even when it happens to name the receiving oplog's owner. Consumer records
  store bytes or a terminal plus `consumer_read_ordinal`, `source_offset`, and the
  `LocalStreamReaderId { introducing_oplog_index, binding_slot }` that names the binding which
  introduced that reader. Nested registrations and the enclosing item record apply atomically.
- **Replay is owner-oplog-only.** A restarted consumer rebuilds bindings and observations from its
  own oplog in ordinal order. Replay performs no source RPC, authorization, or attachment; only
  the live suffix reads the source after the last journaled offset. An unread input may be
  forwarded as its original foreign handle without first attaching or consuming it.
- **A guest observation commits only past the published horizon.** Its owned write calls
  `DurableStreamStore::commit_through` with the reserved index. Every commit flushes the whole
  oplog buffer, so a durable agent's attached published status at or above that index proves an
  earlier commit made the record durable and folded it; the write returns its receipt without a
  commit. Ephemeral status (weaker levels fold without storage) and detached status prove nothing,
  so those writes always commit. The receipt still means durable and folded.
- **RPC result and stream draining are separate.** The caller's durable call completes with the
  result *stripped of streams*, so the RPC `End` may be recorded while items still flow.
  Streaming keys follow the RPC identity rule above. Terminals finalize once; the first selected
  terminal fences competing terminals. Completed replay still validates the recorded terminal.
  Terminal outputs reconstruct from committed records without reattachment.
  The persisted request also retains the original logical streaming origin, so retries and caller
  forks do not rewrite who originated the logical RPC.

Forks copy ordinary oplog entries and append a `ForkCut`. That marker clips retained stream history,
resets live controls, and stores the creation receipt; it does not carry handle aliases or authorship
mappings. The target's `Create` entry records the fork request, not the source's create
request. Entity-invocation requests do not record the internal calling principal: live execution
and replay derive it from the current owner, including every middleware and leaf invocation.
Request matching still checks entity, operation, call mode, input and descendant plan position.
The separate execution `caller`, authority snapshot, guest inputs, recorded environment and
external effects remain unchanged. Inline request bytes are preserved; external payloads are copied
from authoritative contents under the target without decoding or re-encoding them. Cached external
values are not a substitute for copying durable bytes. Repeated forks derive the new owner without
rewriting historical guest observations or logical RPC origins.
Export forks also append `ExportForkInitialized`, which binds their new public session ID,
fresh invocation key and expiry policy. Revert raises the generation/epoch fence before reconstruction,
so handles issued by the discarded generation cannot control the rebuilt streams. Export targets
are built in hidden staged oplogs and published atomically; matching retries trust the immutable
target receipt while that target remains live. Do not model staging by adding provenance to stream
records.

The primary remains `ExecutionStatus::Running` after the guest returns while owned output
streams drain and invocation/session completion runs. `materialize_streaming_result`
(`worker/invocation.rs`) publishes the early result and preserves typed traps during production
and settlement. Both live execution and replay retain invocation-owned context spans until
materialization finishes, so output producers can read the current context and create child spans
after the guest export returns. Resident span cleanup still runs if materialization fails.
Suspension belongs to the outer live invocation or replay boundary, not the
guest-result boundary; interruption must still reach a producer that no longer writes to its
stream. Snapshot calls retain their own settled suspension boundary.

Tests: `tests/rpc.rs::durable_streaming_{output,input}_recovers_after_executor_restart`; full
mechanics and crash windows: `reference/streams.md`.

External Durable Streams use reader/writer resources in `durable_host/external_durable_stream/`,
not a new native stream source or session journal. Serialized `ReadLocal` constructors record
immutable options and an operation-selected auth revision or typed refusal; replay restores that descriptor without another lookup. Each read/append request also records the options and auth, so an incomplete operation can recover its revision after a snapshot skipped its constructor. Resource identity includes that selected revision, not diagnostic resolution time. Resources own no cursor or producer progress.
Finite async reads record a complete payload/checkpoint as `ReadRemote`; appends record the
resource ID and immutable sequence/body/close as `WriteRemote`. SDKs own pending buffers,
producer progress and durable retry timers. Methods use exact request claims and the existing
cancellable completion-delivery boundary; dropping a resource only deletes its table entry.
Completed replay performs no HTTP or secret fetch. Golem forks retain external URLs and producer
identities; they do not issue DS-level forks. See `reference/streams.md` for protocol, auth and
memory boundaries.

Recovery snapshot loads defer stream auth selection, including loads whose cursor is already live. `PrivateDurableWorkerState::is_recovery_snapshot_load` combines suppressed durability with the explicit recovery-load marker or a non-live cursor. Read/append during that load return typed `InvalidRequest` without a lookup or send. Completed operation replay uses its recorded result; incomplete repair validates stable identity and all operation inputs before using the recorded auth. The first new live operation authorizes and selects Current before Start; replayed suffix descriptors do not initialize that new resource's selection. Manual-update loads remain distinct: their constructors authorize and select Current, and their operations run live. Do not widen the existing suppressed-and-not-live authorization bypass to manual updates.

Secret handles carry stable environment, typed owner and secret ID, not a revision (`durable_host/secrets/types.rs`). Synchronous metadata reports `version: none`. Each new reveal authorizes against the handle environment's uncached current owner before a Current+Live read. Success records its selected revision, not plaintext; failure records no successful revision. Completed success replay rematerializes Fixed(recorded)+Historical and validates identity and type; a recorded error performs no registry read. Rotation can therefore change the next reveal of one held handle, while deletion returns typed Unavailable. Stream sends retain the existing Reveal/network/entity restrictions and Historical material reads. Tests: `scope_cards::one_secret_handle_selects_each_live_revision_and_replays_recorded_revisions`, the rotation test in `integration-tests/tests/agent_config/shared_agent_config.rs`, and the Rust/TS deletion tests in `shared_agent_config_live_mutation.rs`.

Reveal is an async NotCancellable ReadRemote call. An attributed Store task retains its Start and terminal independently of the caller's await; dropping that await discards the result rather than cancelling revision selection. An incomplete Start selects Current during repair, while a recorded End pins its revision even without a delivery marker. Historical materialization finishes before encoding and delivery on the original accessor. Nested handles require Hold before recording success; infrastructure failures must retain the call's trap context. SDK borrows retain the outer handle across the await without holding its cell lock. Config acquisition and metadata remain synchronous. Tests in `non_serial.rs` cover sibling progress, rotation, persisted prefixes and observer drop; `scope_cards.rs` covers authorization and nested Hold.

Async `golem:secrets/disguise` borrows the core secret resource independently of reveal. Its resolver checks Hold, not Reveal, and returns no material. Environment owners select `secret`; unsupported agent/tool-owned `principal-secret` and tool/entity egress contexts fail closed before bypass. Host-client resolution additionally checks network permission before the internal revision read and checks destinations on the selected revision even under operator authority or snapshot mode; destinations are never a `PermissionTarget`. Its value source is the environment-state cache (`get_agent_secret`, which clones only the entry at the path) only when that cache holds exactly the wanted revision of an environment secret, otherwise `get_agent_secret_revision` in live mode.

P3 HTTP sends substitute stand-ins (`durable_host/http/egress.rs`, `p3/http/send/egress.rs`). The scan reads header values (whole or mid-value), the path and the query of the recorded head, never the body. Only a new live claim resolves them, inside `start_send`'s build closure after the network decision: each stand-in must be in the sender's table, the sender must hold the secret and reach the origin, and the origin must be a destination of the current revision. The `Start` records one `SecretSubstitution` per (secret, location) with that revision; a refusal is the send's recorded `HttpError` with its `golem-egress-auth: <kind>` text and charges no HTTP call, and a network denial of a send with stand-ins is egress-auth `network` instead of `HttpRequestDenied`. Values never enter a record: `convert_physical_send_request` substitutes them once into the physical request head before the first attempt (headers marked sensitive, path and query percent-encoded outside RFC 3986 unreserved), so every attempt sends the same head while the recorded head keeps the stand-in, and any transport `ErrorCode` text that contains a value is dropped. A value that cannot go to its location (a non-string secret, CR, LF or NUL in a header) fails the send there as a conversion `HttpError`, `internal-error("secret value is not valid in <location>")`, which no retry policy sees. A CONNECT request with a stand-in in its path or query fails the same way, because hyper-util logs at `warn` the path that it strips from a CONNECT request. Every resend re-decides its recorded substitutions only when it actually sends: the `Incomplete` resend records a refusal as its `HttpError`; a refused re-issue or Range resume in `resend_recorded_request` returns `Refused`, so the body ends and nothing is sent. Recorded entries are found by secret identity in the resend's own `Start`, never by position. Completed replay reads no secret. Tool and entity Stores, including native tool sends, refuse any stand-in as `hold`. Redirects are followed by the guest, so each hop is a new send. Tests: `scope_cards::secret_egress`.

`disguise` records a holder-scoped `golem_secret_` token plus 64 random lowercase hex characters only in the `SecretStandInCreated` hint. Each new live call authorizes before reusing or joining the Store-local per-identity reservation. A Store-owned tail task commits the hint before publishing the mapping or releasing successful waiters; pending tokens cannot resolve. No Store borrow or ordinary mutex spans an await, and cancelling the creator cannot cancel that commit or strand followers. Refused commits publish no success. The call's `End` holds a token-free reference to that committed mapping, including the recorded holder. Construction seeds committed mappings from retained status folded through the captured recovery horizon, including hints after an older snapshot, rather than waiting on the status cache. Completed replay resolves the reference through that table without minting or authorizing again; a missing mapping is a recovery error. Suppressed/read-only calls may reuse a committed token but cannot mint one. Revert before mint removes the mapping. Fork copies its original holder and secret owner: completed prefix replay returns the source token, live fork lookup refuses it, and a new authorized fork disguise mints its own token. Public oplog/search render the hint and typed disguise result as `‹secret <path>›`. Processor projection redacts only the hint and forwards token-free terminals without reading their Starts or payloads; arbitrary guest strings are not globally scrubbed. Integration tests live in `scope_cards.rs`; unit tests live in the colocated disguise/status/resolver modules.

The custom Durable Streams HTTP surface uses the public session ID as the invocation's
idempotency key: the invocation ID is derived from the route scope, the session ID, the method,
the agent ID and its fingerprint, and each request derives it again and reads the session's
`DurableStreamSessionStatus`. No separate index maps session IDs. An expired session stays expired;
every request for it answers as for an unknown session. `ExpiryRefreshed` and `Expired` are durable session
records; expiry scheduling uses `ExpireDurableStreamSession` fenced by agent fingerprint, invocation
key and expected deadline. Sliding refreshes are coalesced until they extend the deadline by at
least 10% of the TTL. Only a new origin GET and an accepted or duplicate append count as sliding
activity; HEAD, continuation reads (including long-poll/SSE), repeat PUT, and agent-side production
do not.

## Tool invocations and entity bodies

`durable_host/tool/mod.rs` implements `golem:tool/host@0.1.0`. Tool bodies (sidecars, middleware)
are *entity bodies*: guest code in its own Wasmtime `Store` with **no oplog or cursor of its own**
(`durable_host/entity.rs`). They record into the owner's oplog and share its `ReplayState`
cursor (`OwnerExecution`, `worker/instance/mod.rs`).

- `get_all_tools_access` and `get_tool_model_access` durably record a
  `SerializableToolDiscoverySnapshot`: the optional selected deployment revision plus ordered,
  per-import projected MCP observations, including empty tool lists and exclusions. Live selection
  chooses the latest deployment containing the running owner's component ID/revision, not the
  environment current deployment and not a permanent worker pin. Replay exact-rehydrates fixed
  definitions at the recorded revision (missing is terminal; transient registry failure retries
  the same revision) and reuses dynamic observations without MCP/OAuth. `None` and a selected
  revision with no dynamic observations are distinct. Native names, including unbound ones, are
  reserved before dynamic names; earlier imports win dynamic collisions.
- Dynamic MCP invocation is wired through a synthetic, filesystem-incapable native activation.
  Admission freezes the complete projected tool, protocol version, exact deployment/import source,
  binding and digest in the entity activation. The native body validates that projection, uses the
  executor's shared MCP transport, and records `tools/call` as `WriteRemote` with the ordinary key
  derived from its `Start`. Its encoded remote response is committed before result projection,
  stdout publication, or best-effort 401 feedback; completed replay is therefore offline.
- Dynamic discovery and admission use the shared middleware compiler with installations,
  environment/agent bindings and compatibility mode from the exact deployment snapshot.
  Discovery presents effective metadata without changing the lookup name. Admission pins the
  chain and unchanged MCP leaf projection in the ordinary entity plan. Incompatible refreshed
  definitions fail closed without selecting a later colliding import. Authority scopes intersect
  across environment and agent, then revealable secrets narrow to readable secrets. Explicit
  bindings, including all-keys bindings, are persisted and hashed; absent dynamic bindings deny
  config/secret access. Missing required middleware records fail rather than produce an empty chain.
- A remote `-32602` triggers a separate durable `ReadRemote` presence observation with a forced
  exact-source refresh. Quota suspension or a crash can repair that read while preserving the
  committed call. Present or
  observation-missing is `InvalidInput`; observed absence is `InvalidToolName`; MCP `isError`
  becomes a custom tool error. Fixed discovery exact-rehydrates its recorded deployment revision,
  while dynamic execution uses the source and full projection frozen at admission.
- `dispatch_tool_call` claims (replay) or creates (live) an `EntityInvocationDurability`, a
  `DurableCallSession<GolemEntityInvoke, LeaveIncompleteOnDrop>` in the owner's oplog. Its
  `Start` index is the entity invocation id; body host calls carry `parent_start_index`.
- `InvocationExecutionMode` comes from `has_visible_terminal(start_index)`.
  `ReplayingCompleted` **re-executes the body's guest export** (`invoke_tool_sidecar`) with its
  durable host calls replayed from the owner oplog, then validates the claim
  (`StartClaim::owned_tool_invocation`) and releases the recorded terminal: no repeated external
  effect, but a second guest call. The body is re-executed rather than replaced by its recorded
  result because the entity Store shares the agent's filesystem (attached to the owner's
  `AgentFilesystem` generation via `OwnerRuntimeResources`): files the body wrote are agent
  state and must be reapplied for the agent's own replay to see them, in the recorded order of
  their file operations. Exception: a terminal recorded with
  `body_execution: Skipped` is returned without invoking the export.
- `HistoricalReconstruction` fences keep the primary's `PendingReplayToLive` fail-closed until
  every completed body has validated (`primary_publication_requires_completed_reconstruction_validation`).
- A replayed body whose entity `Start` has a recorded `Cancelled` is aborted only after it claimed
  every call it recorded (`coordinate_entity_reconstruction`, `BodyRecords`,
  `await_body_records_claimed`). Every record of the body precedes its `Cancelled`, so the
  condition covers exactly those calls: a closed call returns its recorded result, and an unclosed
  `LeaveIncompleteOnDrop` call that was in flight at the live cancellation is claimed, and its
  resolution waits instead of reporting `Incomplete` (so it is never repaired) until the abort
  drops it. The `Start` stays incomplete in history, as the live run left it. A claim past the
  recorded calls waits too (`BlockedOn::ActiveBody`), and so does a positional or stream read of
  the body that would otherwise reject live continuation (`await_cancelled_body_abort`): the
  live run issued it after its cancellation point. These waits last only while the body is an
  active reconstruction body; a claim, resolution or read under it made after it settled, such
  as the disposal of one of its resources, is decided as for any settled body. A body that
  returns with a recorded call unclaimed is a divergence. A body that blocks forever before it
  reaches a recorded call hangs replay instead of failing; no structural check detects it.
- `worker/invocation.rs::permanent_tool_guest_trap` isolates only its fixed Wasm
  instruction-trap allowlist and uncaught Wasm exceptions. Agent and tool classification share
  `model::deterministic_guest_trap`, including GC cast failures, array bounds failures and
  oversized allocations. Agent stack overflow keeps its separate classification; tool host-call
  markers take precedence over the predicate. GC heap OOM remains a resource failure.
  The tool terminal has `body_execution: Trapped` and
  `RemoteInternalError`. Typed quotas, policy exhaustion, `WorkerOutOfMemory`, infrastructure
  and lifecycle failures retain owner recovery even when the retry decision is exhausted.
  Physical Wasmtime Store destruction retains the original `Ctx` for cleanup. Supervisors
  independent of the caller Store cancel a failed parent's descendants while preserving selected
  outcomes and unrelated siblings. Replay re-executes trapped bodies and recorded host calls to
  reconstruct shared filesystem effects and partial stdout, then validates the exact terminal
  and descendants without repeating completed external effects. Stream completion is independent
  of the structured result; already-completed streams remain completed.
  Allocation-dependent `memory.grow` backing refusal returning -1 and leading to panic is a
  separate preexisting nondeterminism limitation. This contract provides no universal isolation
  guarantee and introduces no fork or snapshot recovery.
- Entity and native-tool invocation spans open on the invocation `Start` and close on its
  `End`/`Cancelled` terminal. `set_entity_invocation_scope` restores the recorded invocation
  context before the body runs; keep this reconstruction boundary covered.
- Every live admission, ambient or underlying, authorizes the command and arguments its layer
  receives, after replay claims and boundary projection; entity Stores authorize with the owner's
  generation-bound canonical live wallet and the caller's inherited invocation scope. Stores retain
  scopes and derived surfaces, not independent live membership. Accepted wallet commits publish
  through the status actor even if their producer is cancelled; owner-wide interest is the union
  of wallet, scope and admission-candidate contributions. Historical bodies retain recorded wallets
  and pins until their own live transition, never borrowing the latest live snapshot. Guest
  `self-wallet` and `self-version` reads are `ReadLocal` calls whose `End` records the exact
  observed view, so replay returns each read's own observation whatever card events it applies
  around it; an incomplete read completes live at its own `Start`. Card authorization decisions
  are recorded in the same way (see "Card authorization decisions"). The root `Start` records the
  pinned chain plan; descendants record root plus position, and every occurrence retains the
  original calling principal and typed static installation parameters. Component and host leaves use the
  same dispatch path.
- Middleware can start its next layer repeatedly and concurrently. Each result has independent
  `get`/`cancel`; dropping the observer does not cancel execution. Handler return revokes new
  admissions, while already admitted children remain owned until full operation settlement.
  A parent body terminal may precede child settlement.
- Typed stream mappings are materialized durably while the producer/session remains alive, but a
  result is exposed only through the entity completion. Underlying stdout is an ordinary writer.
  Only actual result awaits add call-graph edges, which `WouldDeadlock` checks.
  Store or executor loss stops resident drains without recording EOF; reconstruction resumes
  from durable input offsets. Normal settlement finalizes the session and cancels unread inputs.
- Entity admission does not modify history. Reconstruction repairs eligible incomplete calls
  at their own `Start`, preserving completed sibling work and committed outcomes. A nonresumable
  handle reports typed loss; application code must explicitly open and initialize another session.
  Loss does not prove that an earlier write failed.
- SDK sagas compensate and loop in guest code. New attempts append new calls and retain earlier
  attempts and compensations. After each fully compensated failed infallible attempt, resolve the
  policy with verb `saga`, noun the agent URN, and `attempt`/`error-kind` properties. The host's
  `next-retry-delay` uses the existing evaluator and an opaque binary continuation; SDKs pass it
  unchanged and use durable clocks and timers. No selected policy means the agent default.
  Unbounded policies are rejected with a typed policy failure, not an invented attempt limit.
  Count/time/never exhaustion returns a typed guest failure; selector/evaluator errors retain the
  original failure. Bounds keep attempts finite without rewinding history.
  TS, Effect, Scala and Go compensate caught failures in reverse order. Fallible helpers propagate
  the original exception/panic only after complete rollback; partial rollback retains both failures.
  Effect external cancellation stops retries and retains original and compensation evidence in
  `Cause`; self-interruption is policy-retryable. Rust WASM panic aborts without compensation;
  Result failures are typed, and `infallible_transaction` returns Result for compensation failure,
  policy errors and exhaustion. MoonBit exposes the retry API but has no public saga helper.
- Guests cannot disable recording, group effects into atomic regions, or get/set an execution
  cursor. External operator revert/fork remains available at validated cuts. `oplog-commit` is a
  replication barrier, not an external transaction commit or an undo operation.
- Startup seals deferred append admission for the old runtime and waits for accepted HTTP frame
  recordings and custom-call initiation coordinators. A transport-held old body cannot append
  after sealing. Destructive cuts also fence and drain the durable-stream producer, then reload
  it from repaired history. Tool failure election keeps driving Store tasks across secondary
  task errors until cancellation selections and body drainage finish.
- The status actor retains the committed prefix preceding the current invocation in memory.
  Detached repair tries it through ordinary baseline validation before the persisted checkpoint;
  Revert invalidation or a missed receipt falls back without changing correctness. Retention
  adds no storage write or foreground wait; existing snapshot checkpoints remain unchanged.

Detailed mechanics, including scheduling and memory admission: `reference/tools.md`.

## External-effect boundaries

| Peer | Guarantee | Who enforces it |
|---|---|---|
| Durable Golem agent (RPC) | Exactly-once logical invocation and result | Target's durable queue + shared key |
| Ephemeral Golem agent (RPC) | At-most-once per accepted invocation; no resumption after target loss | Fail-stop target, deterministic target ID (`AgentId::ephemeral_invocation`) |
| Oplog processor installation | Exactly-once delivery of each oplog batch | `services/oplog/plugin/`: deterministic batch key (`oplog_processor_idempotency_key`: environment, source agent, installation ID, first/last index → UUIDv5) and per-installation `confirmed_up_to`/`sending_up_to` checkpoints persisted in `AgentStatusRecord.oplog_processor_checkpoints` |
| External HTTP/TCP/DB/etc. | Exactly-once only if the peer honours an idempotency key; otherwise retries in the ambiguous crash window are visible | Outgoing HTTP reserves an `IdempotencyKeyPosition` before asynchronous admission, then calls its `derive(start_index)` through `p3/http/send/headers.rs` and `http/policy.rs`, unless the guest set a key. Retries reuse the prepared header. Golem also offers `golem:api/host.generate-idempotency-key`; the peer must deduplicate. |

Four exactly-once contracts coexist and must not be conflated: RPC exactly-once (one logical
target invocation per key), oplog-processor delivery (batch key + checkpoints), stream-item
exactly-once (each `StreamOffset` consumed once per consumer session, owned by
`durable_stream/mod.rs`/`durable_session.rs`), and exactly-once finalization (one terminal per
stream, the first terminal fencing competing terminals). Terminal origin is independent of
author and outcome: reconstruction validates the recorded prefix, then reproduces a `Source`
terminal exactly or stops at a `Control` terminal without waiting for the source. A change that
satisfies one does not imply the others.

Oplog processors have the explicit persisted `OwnerKind::OplogProcessor` and resolved
`ResolvedOwnerContext::OplogProcessor`. Their Create records durable mode and the owner component,
but no agent type or canonical key. Internal local delivery and system-only
remote delivery use dedicated processor admission; the reserved processor namespace is a
consistency check, not authority. The selected component revision must export the processor
interface, whether or not it also declares agents. Ordinary agent creation rejects processor
names and generic non-agent components. No agent constructor is queued for a processor.

Processor batches use the ordinary committed invocation queue, durable results, RunningWorkers
index and outer-loop reconstruction. Scheduler activation reconstructs only an existing
incarnation; it cannot recreate a deleted processor through agent admission. Processor owners
accept `ProcessOplogEntries`, not agent initialization, methods or external-tool invocations.
They retain component-level environment defaults, files and permissions, and have no attached
forwarding plugins. The forwarder fills the pinned installation's config against the pinned
processor schema. The processor executor restores the typed entries from the durable batch input
as invocation state. The owner-config import checks the requested type and reads that state only
for calls attributed to the batch, without recording another copy as a host result.
With both snapshot exports they use `oplog_processor_snapshotting`;
otherwise they use `default_snapshotting`. Snapshot lowering branches on the resolved owner:
a processor passes an empty constructor record to load-snapshot, while an agent passes its
recorded constructor parameters. A component agent missing those parameters fails owner
resolution; a standalone tool owner cannot load a snapshot and has snapshotting disabled.
Before sending a batch, the source commits its target,
range and serialized delivery snapshot in `OplogProcessorCheckpoint`. The snapshot pins the
installed plugin and source metadata, including the guest-visible status, revision, environment
and configuration. Its status contains only the guest-visible status, revision and latest retry
state. Historical host indexes and processor checkpoints are excluded so snapshot size does not
grow with source history. Reconstruction reuses this snapshot rather than current source metadata, even
when the plugin is no longer attached. Both local and remote ambiguous failures retain the recorded
target: a missing response does not prove that admission failed. Confirmation clears the snapshot
but retains `source_component_revision`; public rendering resolves an agent's installation at that
revision even after an update removes it. Standalone owners instead select installations from the
full activation pinned in `Create.standalone_tool`: tool list then middleware occurrence lists,
with distinct installation IDs even when installations share a grant. New batches and locality recovery
use that pin without component-plugin lookup; status sets record membership only. Pending execution
also derives from the returned owner's winning Create pin, so Create-before-Pending recovery never
rediscovers activation. Public standalone Create and confirmed checkpoints use the pin internally
without exposing activation or secrets. Hosted entries stay with their agent's processors, and
standalone activate/deactivate is refused. Request equality still compares the full delivered request;
it has no processor-specific exemption.
The batch caller is part of that request: the installed plugin's `installed_by` account as original
and the source agent as immediate, both pinned by the delivery snapshot. The first batch also
creates the processor owner, so its caller is the owner's recorded creator.

The status fold tracks active plugins and processor checkpoints together. It keeps checkpoint progress while a plugin is active or a batch is in flight. When a checkpoint confirms the outstanding batch for an inactive plugin, the fold drops the checkpoint. A later activation starts at its own index. The same rule applies at a checkpoint or chunk boundary. The resident forwarder is unchanged.

## Permission-card handles

Persistent `derive` and `derive-from-wallet` return the host-tagged `persistent-card` sum:
`concrete` or `template`. Child slots name the eventual installed holder, not the caller.
A template parent must be in the caller's wallet and is resolved for that caller. Every possible
child instantiation must attenuate against that resolved parent. The stored card keeps its original
slots; the universal envelope is proof only. Explicit derivation inherits the exact parent
negatives and adds requested denials; wallet derivation takes complete bounds. Slot-bearing denials
cannot supply universal proof evidence; concrete inherited denials remain. `derive-scope` stays
concrete and rejects requested slots with `InvalidPattern` and an explicit message. A slot-bearing
tool owner does not resolve aliases against caller metadata; metadata-dependent short flags are
rejected instead.

A persistent permission-card handle (from `self-wallet`, `derive`, `derive-from-wallet`, or a
received value) caches no liveness. Every guest operation that resolves one — the `id`, `parents`
and `expires-at` accessors, `inspect-card`, `derive`, `derive-scope` and `install-card` — first
runs a `ReadRemote` durable call, `golem::permissions::types::card-liveness`
(`durable_host/permissions/mod.rs::resolve_permission_card`). Live, it asks the card service and
records `Live(card)`, `Revoked` or `Expired`; replay returns the recorded answer and never asks
the card service again. A failed lookup, or an answer that omits the card, traps and leaves the
`Start` incomplete, so recovery asks again; no error is recorded. The answer never depends on
wallet membership; the operation's recorded authorization decision holds the wallet data that the
operation uses. A revoked or expired card gives `card-revoked` or `card-expired`; the accessors
trap. `revoke-card` resolves its handle inside
its own recorded call. Runtime-card creation (`persist_runtime_card`) records a typed refusal in
its `End` when the card service refuses a child because a parent is no longer live. The card
service reports an expired card as revoked, so the parent's expiry decides between
`card-expired` and `card-revoked`. Creation repairs an interrupted call only while its repair
authorization still holds. Otherwise it revokes the card the interrupted attempt may have
created and records the refusal; the guest has not observed an incomplete call, so either
outcome is a valid first observation. The registry never creates a revoked runtime card id
again (`RuntimeCardCreation::Revoked`), so a later repair of a refused repair that failed before
its `End` records `card-revoked` instead of retrying. `install-card` of a template card records
the same typed refusals in its `install-card-transfer` `End`. Tests: `tests/scope_cards.rs::{cached_child_handle_reports_its_self_revoked_card_before_and_after_replay,
received_card_replays_its_recorded_liveness_after_an_external_revocation,
externally_revoked_cached_handle_returns_typed_errors_and_its_accessors_trap,
cached_handle_reports_card_expired_after_its_lifespan,
derive_from_a_card_that_expires_before_its_creation_records_card_expired,
a_refused_repair_that_fails_after_revoking_its_card_settles_with_card_revoked}`.

Every `golem:permissions` import except `kernel-introspection` is an `async func`, registered
`concurrent | trappable` (`permissions/{handles,inspect,derive,revoke,wallet}.rs`): the `id`,
`parents` and `expires-at` accessors, `inspect-card`, `derive`, `derive-from-wallet`,
`derive-scope`, `revoke-card`, `self-wallet`, `self-version` and `install-card`. Each async import
reads or takes its handles in one import window, then runs its durable calls in a retained,
attributed Store task (`retained_access`): sibling guest tasks run while it waits, and a guest
that drops the import does not cancel the calls. A dropped `derive`, `derive-from-wallet`,
`install-card` or `revoke-card` completes and keeps its effect; only the guest result is
discarded. Each operation records exactly
one guest completion marker, on the call whose result ends it. An accessor on a scope-card handle
runs no durable call, and on a persistent handle its `card-liveness` call delivers. `inspect-card`
decides first: a denial, a scope-card handle or an invalid handle ends the operation at the
decision, and an allowed decision on a persistent handle settles host-internal
(`settle_host_internal`) before the `card-liveness` call, which delivers. `self-wallet` and
`self-version` deliver their own `ReadLocal` call. `self-wallet` creates its handles at delivery
(`push_wallet_handles`): the handle of the lent scope card belongs to the attributed invocation and
is held only while that invocation is still bound to the scope card; otherwise it is created
retired. The wallet read (`call_coordinator.rs::active_agent_wallet_cards_snapshot_initiation`)
holds the owner's card-event boundary in one worker task, without a Store window, and then applies
the scope roots in one Store window only when the admitted scope card is unchanged. `derive`
decides in a recorded call, resolves the parent's liveness, reads `WallClockNow` and delivers on
`persist-derived-card`; `derive-from-wallet` does the same after its parent-selection decision.
Every earlier call settles host-internal, and a refusal ends the operation on the call that refuses.
`derive-scope` reserves its mint ordinal when the import is called, decides every parent, resolves
the liveness of each persistent parent and creates the scope handle at delivery. `revoke-card`
takes its handle at the call and delivers on its single `persist-revoked-cards` call.
`install-card` takes its handle at the call, resolves liveness, decides, reads the clock for a
template card and delivers on the transfer call. The install decision records whether the source
card was in the owner wallet, and the live transfer start refuses a source card that the decision
saw in the wallet and that has left it since. Tests: `tests/scope_cards/non_serial_imports.rs`.

A lent scope card is decided in the `Start` of the `invoke-and-await` call that lends it. Whether
a scope-card handle is held or retired follows card-event boundaries, and live execution and
replay reach those at different points, so no guest-visible outcome may be read from that state
outside a recorded call. Before any `Start`, the call refuses only a handle that is invalid or
names no scope card (`permissions::LentScopeHandle::capture`), which depends on the resource
table alone. A live call decides the lend at a synchronized card-event boundary, together with
its target permission (`permissions::decide_scope_card_lend`, `concurrent/call/start.rs`): it
refuses a handle that the attributed invocation does not hold, a card that the export return
hid, and a card with a root in the owner's revoked set or an expired root. A refusal is the
`Start`'s denial (`denied_rpc_request`), so the call records one `Start`, one `End` and one
marker, dispatches nothing, and the guest gets `rpc-error::denied`; an allowed lend records the
scope card in the request. Replay and incomplete repair claim the `Start` by its identity, take
the recorded denial or the recorded scope card (`RpcCall::lending`) and never decide again. A
call that lends no scope card records no lend. Tests:
`tests/scope_cards/non_serial_imports.rs::{scope_card_lend_*, scope_card_lend_after_a_sibling_revoked_its_root_is_recorded_denied}`.

Source transfer progress is status state, not an oplog scan. The fold keeps
`AgentStatusRecord::source_card_transfers` (`worker/status/fields.rs::calculate_source_card_transfers`):
per transfer ID the first `CardDerived` (linked by its `transfer_id`), queued `TransferStarted`
payload, `CardTransferStarted` and `CardTransferConfirmed`, or `Conflict` when two records of one
kind differ. Every producer commits through the status actor, so the boundary's prepare and
confirm steps and the guest `install-card` path read `get_repaired_status()` and no oplog entry.
The index is sticky across skipped and deleted regions and keeps confirmed transfers. A repair
after `CardDerived` reuses the recorded child instead of creating it again. Tests:
`tests/api/mod.rs::pending_source_card_transfer_boundary_reads_no_oplog_entry`,
`tests/scope_cards.rs::template_transfer_repaired_after_its_derived_child_reuses_the_child`.

### Card authorization decisions

Guest `search-oplog.get-next` authorizes a 100-index window from the search cursor. The host caps
the candidate budget to the window size, also at full retention. Revision lookup and the pinned
oplog end are separate metadata reads. A batch can advance the cursor without finding a match,
and each new live
batch checks the grant for its own window. Completed calls replay their recorded results. Guest
`get-oplog` and `search-oplog` batches and `enrich-oplog-entries` attribute each entry. The
attribution reads the owning `Start` entries of an entry; for each owner outside the window (or
outside the entries passed to `enrich-oplog-entries`) it checks the grant first, and a denied owner
refuses the call with `permission-denied` without reading the owner. The public form of an
`AgentInvocationFinished` reads the `AgentInvocationReturned` that it refers to, and the public form
of an RPC or a tool `End` reads its `RemoteResult` session record. A guest batch and
`enrich-oplog-entries` check the grant for such an entry outside the window (or outside the passed
entries) before they read it, and refuse the call with `permission-denied` without reading it. The
public form of an RPC `End` also reads the RPC `Start` and checks it in the same way, although the
`Start` owns the `End` and the attribution checks it too: the two read the retention separately, and
the retained start can move back between them, as after the agent is deleted and created again,
so the attribution can skip a `Start` that the public form reads. A referred entry or an RPC `Start` below the retained start is
neither checked nor read: the call fails as expired. `enrich-oplog-entries` neither checks nor reads the divergence
index of a `FailedUpdate` below the retained start; the expected request stays unknown. It names the
divergence indexes with the retention that its grant check reads, and reads no divergence that this
retention omits, also when the retained start moves back before the read, as after the agent is
deleted and created again. When a
`FailedUpdate` in a guest batch has
its divergence index outside the window, the batch also checks the grant for that index, as
`enrich-oplog-entries` does, and is refused with `permission-denied` when the grant does not cover
it. A failed batch, such as a refused one, leaves the resource as it was, also its component
revision. A `get-oplog` resource that starts at index 0 starts at index 1, so its grant check covers the
indexes it reads.
A guest read reads one incarnation of its agent. The first successful batch, also an empty one,
records the fingerprint of the agent in its response (`HostResponseGolemApiOplogChunk.fingerprint`),
and `apply` keeps it in the resource, in a live run and in replay; replay of a completed batch
resolves no agent. A later live batch fails with `agent-not-found` when the agent does not exist or
is another incarnation: it checks before it reads the entries, and again after its reads, also
when a read failed, because the oplog storage of an agent that was deleted and created again under
the same ID has the same key. The reads include the status fold of the first batch, which gives
the component revision at its start. When the agent is still the incarnation, the batch keeps its
own error. A failed batch keeps the fingerprint. Tests:
`tests/scan_budget.rs::a_guest_read_of_another_incarnation_is_not_found`,
`a_guest_search_of_another_incarnation_is_not_found`,
`a_guest_read_with_an_empty_first_batch_keeps_its_incarnation`,
`a_first_guest_batch_whose_status_lookup_a_deletion_overtakes_is_not_found`,
`a_first_guest_search_batch_whose_status_lookup_a_deletion_overtakes_is_not_found`, and the four
`a_guest_{read,search}_batch_that_a_{recreation,deletion}_overtakes_is_not_found` tests.
A guest `enrich-oplog-entries` keeps the fingerprint of the incarnation that its grant check
authorized, in a live call and in the repair of an incomplete call. After its reads of the writers
and owners outside its entries, also when a read failed, it fails with the not-found error of the
guest reads (`OPLOG_AGENT_NOT_FOUND`) when the agent does not exist or is another incarnation,
before it records the response, so a line does not name a writer of another incarnation. Replay of
a completed call restores the recorded response. Tests:
`tests/scan_budget.rs::an_enrichment_that_a_{recreation,deletion}_overtakes_is_not_found`.
A guest batch that starts after index 1 takes the component revision at its start from the latest
status of the agent, not from a scan of the entries before its start. A `Revert` entry records the
revision that the agent runs the entries after it with (`restored_revision`, the revision of the
retained history in the status fold), and `OplogEntry::specifies_component_revision` returns it, as
it returns the revision of `Create` and `SuccessfulUpdate`. Every public oplog read, guest or
remote, walks the entries in order and switches the decoding revision at these entries: an entry in
a dropped region decodes with the update before it, and the entries after the revert with the
restored revision, also in a batch or page that continues after a later revert. Every read decodes
the output of an `AgentInvocationFinished` with the revision that the entry recorded. A guest
batch takes the revision at its start from the status: `component_revision_switches` holds the index
and the revision of every entry that switches the revision, also inside dropped regions, and
`worker::status::decoding_revision_at` gives the revision of the last switch before the start. So a
guest batch that starts inside a dropped region after an update decodes with the revision of that
update, as a read from index 1 does.

Card events are hints. When replay commits a recorded entry, `skip_forward` publishes every card
event up to the next recorded entry, and the next authority boundary applies them. A decision that
records nothing therefore sees on replay the card events that live execution applied only to a later
call. So `inspect-card`, `derive`, `derive-from-wallet`, `derive-scope` and `install-card` each make
their authorization decision in a `ReadLocal` call (`permissions/decisions.rs::record_card_decision`):
`golem::permissions::inspect::inspect-card-decision`, `golem::permissions::derive::{derive-decision,
derive-from-wallet-decision, derive-scope-decision}` and
`golem::permissions::wallet::install-card-decision`. The request holds the ID of the agent or entity
invocation that the deciding host call is attributed to (`None` for work no invocation is attributed
to) and the card ids of the handles. It records the attribution itself, not the fallback to the
loop's invocation, whose key after a snapshot is random; replay and repair trap when the recorded
invocation differs from the attributed one. The `End` (`PermissionCardDecision`) records the
outcome, allowed or the typed permission error, and on success the serialized data the operation
continues with: the wallet copy of the `derive` parent, the selected `derive-from-wallet` parent,
each `derive-scope` parent (a valid scope card, the wallet copy of a persistent parent, or the
refusal of an unusable parent), and the `install-card` target with its holder identity. Replay
returns the recorded decision; the rest of the operation is deterministic from it and from the
recorded `card-liveness` answers. Each decision keeps its place relative to the handle's liveness
call: `inspect-card`, `derive` and `derive-scope` decide first, `install-card` resolves its handle
first. A repaired incomplete decision decides at its own `Start`. Tests:
`tests/scope_cards.rs::card_decisions_survive_reconstruction` and its cases.

## Wrong model → right model
| Wrong | Right | Fails under wrong model |
|---|---|---|
| "HashMap iteration / poll order makes the guest nondeterministic, so replay must tolerate different calls." | Guest inputs are recorded; same inputs ⇒ same calls. Different calls = executor bug. | `no matching Start` / `unexpected_oplog_entry` errors in replay tests |
| "Cursor reached the end, so I can do the live effect now." | `StoreReplayState` separates authority from cursor position: `Primary` reads shared publication after `publish_primary_live`; `CompletedEntityReplay` stays false; `IncompleteEntityReplay` needs its continuation gate; `LiveEntity` is always true. | `pending_replay_to_live_is_fail_closed_until_finished`, `entity_store_liveness_is_scoped_to_its_invocation_mode` |
| "The voluntary-suspension predicate gates interruption or recovery." | It only defers proactive yielding while live work progresses; explicit interruption and arbitrary Store loss still use ordinary reconstruction. | Simulated-crash tests at arbitrary points (`simulated_crash`, `interrupt`) |
| "Restart differs from suspend." | Both discard the `Store` and reconstruct. | `counter_resource_test_2_with_restart` (state continues across an executor restart), `reacquire_permits_restart_preserves_accepted_queued_live_invocation` |
| "Losing a shard reconstructs the agent, like a restart." | It is retired instead: that generation is stopped without writing its status, dropped and never restarted. Only the executor now holding the shard reconstructs it — the new owner, or this one if the shard came back at a higher epoch. | `worker/mod.rs::a_failure_that_is_a_lost_shard_is_given_up_on_every_path`, `services/oplog/tests.rs::a_fenced_oplog_refuses_new_adds_and_keeps_the_indices_it_handed_out_readable`, the fence tests in `tests/indexed_storage.rs` |
| "A card handle can answer from its cached card, or from wallet membership." | A held handle outlives revocation and expiry, and wallet membership at an arbitrary point is not a recorded input. Each use records the card service's answer as `card-liveness`. | `received_card_replays_its_recorded_liveness_after_an_external_revocation` |
| "A retried RPC attempt executed the target again." | Same key ⇒ same target invocation; count target mutations, not attempts. | Provider-side counter tests in `tests/rpc.rs` |
| "Repair should generate a fresh RPC key." | Repair retains the call's own `Start` and derived key. A new saga attempt appends new calls. | RPC crash-recovery tests |
| "Equal return values prove deduplication." | Deterministic echoes are equal even with duplicate execution; count side effects. | Counter-based RPC tests |
| "A snapshot load is just a fast-forwarded replay, so its host calls are recorded/consumed like any other." | Snapshotting mode (`durability_is_suppressed`) neither appends nor consumes; the loaded state replaces skipped history from a revision-scoped baseline. | `tests/hot_update.rs::{auto_update_invalidates_snapshot_from_previous_revision, automatic_snapshot_invalid_entry_fallback_recreates_replay_context}` |
| "A start from a snapshot can run the core initializer with durability suppressed, because the snapshot restores the state anyway." | The initializer runs before the load, and the application snapshot does not hold the state that the initializer derived from its durable inputs (seeds, clocks, environment); with durability suppressed, those calls would run unrecorded and get fresh values. Recovery replays the bootstrap range that the restore point names on a bootstrap cursor; a snapshot-based update target records and replays its own block, and a snapshot-assisted one replays the selected record's block. | `tests/durability.rs::automatic_snapshot_every_2nd_invocation`, `tests/hot_update/initializer.rs::{a_periodic_snapshot_after_a_snapshot_based_update_recovers_from_that_snapshot, a_snapshot_assisted_update_replays_the_source_initializer_block_for_its_target}` |
| "The Store has one current invocation, so host code can read the invocation from Store fields." | Host code reads the entry of the invocation its task is attributed to (task group, then Golem's scoped value); only unattributed work, agent-level work and work of a replaced invocation fall back to the loop's entry. One exception is the caller: `caller()` and the outgoing calls of a task of a settled invocation use the caller that invocation was called with, which `InvocationCallers` keeps while one of its task groups lives; the `invocation-id()` and authority of that task still come from the loop's entry. The guest never names its invocation. | `invocation_context.rs::a_spawned_guest_future_reads_its_method_invocation_live_and_after_restart`, `scope_cards.rs::card_decisions_survive_reconstruction`, `non_serial.rs::the_late_end_of_a_settled_invocation_keeps_the_caller_of_a_newer_invocation` |
| "Spawned continuations can live in Store memory after the invocation finished." | Store memory is disposable; only oplog-backed work survives. | Restart tests after `AgentInvocationFinished` |
| "The result waits for background work, so `Finished` is the invocation's last entry." | The result is recorded and published at the export's return (`task.return`). Background work drains after it, unbounded by the invocation and tail-work limits, and its `Start`/`End` entries follow `Finished` until `AgentInvocationSettled`; the next invocation starts after that. Authority, not attribution, ends at the return. | `background_work.rs::{the_result_arrives_before_the_background_work_ends, a_restart_after_the_result_completes_the_pending_background_work, the_invocation_and_tail_work_limits_do_not_bound_the_drain}` |
| "Rewinding the cursor recreates the worker." | Only the outer loop recreates metadata/revision context. | `tests/hot_update/snapshot_assisted.rs::snapshot_after_auto_update_recovers_with_updated_component_context` |
| "The stream bus / socket is where stream items live; losing a reader loses items." | Producer oplog is authoritative; the bus is a live-tail optimization over committed records; consumers resume by offset. | `durable_streaming_output_recovers_after_executor_restart`, `callee_recovery_continues_output_after_committed_item` |
| "A stream reference stays valid as long as the target agent id exists." | Liveness is bound to the durable `AgentFingerprint`; a recreated agent is a different producer. | Fingerprint-mismatch unit tests in `durable_session.rs` / `durable_stream/mod.rs` |
| "A completed tool replay either skips the body entirely, or must redo its external effects." | The body's guest export is re-executed; its durable host calls replay from the owner oplog; the recorded terminal is validated and released. No repeated external effect. | `completed_tool_replay_bypasses_current_attachment_memory_pressure`, `deterministic_stream_crash_checkpoint_matrix` |
| "An entity body has its own oplog and cursor." | Bodies record into the owner oplog under `parent_start_index` and share the owner's cursor. | `concurrent_tool_attempt_identity_survives_reordered_admission_and_replay` |
| "`AttemptId::fresh()` in a replay-sensitive path breaks determinism." | Randomness is fine when appended and committed before observation and read back on replay. | Consumer-journal replay in `durable_session.rs` |

## Retries: in-function versus trap-based

A guest trap is permanent. Return an error for a transient condition and use a retry schedule;
application-level errors need application-level handling and do not automatically activate a host policy.
A Rust panic is permanent even in code that formerly used `atomically`; it does not retry the block.

The explicit `golem:api/host.trap` function wraps `wasmtime::Trap::UnreachableCodeReached` with
the guest-requested reason. It becomes `AgentError::DeterministicTrap` and is never retried.
This rule does not change the retry-policy handling of generic `AgentError::Unknown` errors.
Do not predicate retry policies on `is-idempotent`; the host no longer supplies that property.

A failed durable call has two retry paths (`durable_host/durability/retry/mod.rs`):

- **In-function retry** re-runs the effect inside the same host call under the same `Start`.
  A transient failure can enter this loop for any of `ReadLocal`, `ReadRemote`, `WriteLocal`,
  or `WriteRemote` unless the protocol excludes it. The resolved `NamedRetryPolicy` must permit
  another attempt. The delay must fit `max_in_function_retry_delay` or, for a call that waits
  durably, `MAX_DURABLE_RETRY_WAIT`. Each attempt appends and commits an
  `OplogEntry::Error { retry_from, retry_at, retrying_start_index, .. }` hint; repair of a
  `Start` left incomplete during the wait first waits the rest of the backoff until the
  `retry_at` that names it, which its `End` or `Cancelled` ends.
  RDBMS transaction statements bypass this loop: transaction membership and statement retry
  refusal belong to the RDBMS protocol, independently of incomplete-repair authorization.
- **Trap-based retry** is the fallback when the controller returns `FallBackToTrap`. If the
  invocation traps, `on_invocation_failure` decides whether to reconstruct the worker and replay
  to `retry_from`. On `Exhausted`, the inline loop returns the failure for persistence.

**Incomplete-call repair** is a separate decision during replay. `can_reexecute_on_incomplete_replay`
allows a top-level call to repair its own `Start`. A child needs authorization from its protocol
owner, which decides whether to repeat the effect or record typed resource loss.

For a selected policy containing a `TimeBox`, the persisted retry state also carries the
sequence's first-decision timestamp and a monotonic elapsed high-water mark. Policy evaluation
uses `max(previous_elapsed, now - started_at)`, so restart/replay and a backward wall-clock step
cannot reset the elapsed budget. The first decision sees zero elapsed, and the canonical
`elapsed >= limit` boundary gives up. Policies without a `TimeBox` retain their existing state.

See `reference/retries.md` for the retry rules and tests.

## Review checklist for executor changes

1. Does every new nondeterministic host interaction go through `begin_durable_function` and a
   `DurableCallSession`? Check two decisions independently:
   - On a transient failure, do the protocol, retry policy and delay permit inline retry?
   - On replay of an incomplete `Start`, is the call top-level or did its protocol owner authorize child repair?
2. Does the replay path claim by identity and fail on missing `Start` rather than skipping?
3. Is guest observation recorded (`CompletionDelivered`/`Discarded`) as the tail op of the host
   function, and is the replay boundary preserved?
4. Is any live effect gated on published liveness, not cursor position?
5. After an arbitrary `Store` loss at any point, is every obligation either in the oplog or
   deterministically recomputable from it? List the crash windows explicitly.
6. Is every identity that replay must reproduce derived from oplog indices, keys or *recorded*
   values? Randomness is fine only when appended and committed before the guest can observe it
   and read back on replay; unrecorded guest-observable randomness is a bug.
7. Does acceptance of remote work return only after `PendingAgentInvocation` is committed?
8. Does the change alter oplog shape? Audit every consumer — `is_hint()`, the WIT `oplog-entry`
   types, cut-point validation (`worker/cut_point.rs`), status folding (`worker/status.rs`),
   public oplog rendering. Reverted entries must not constrain the retained history's recovery.

## Debugging workflow

1. Get the oplog: test DSL `get_oplog` / `search_oplog`
   (`golem-test-framework/src/dsl/mod.rs`), or `golem-cli agent oplog`. Locate the last
   `AgentInvocationStarted`, then walk `Start`/`End`/marker pairs.
2. Classify the failure:
   - `unexpected_oplog_entry` / no matching `Start` → determinism break. Find which host input
     differed (missing recording, wrong request-identity match, delivery at wrong boundary).
   - Hang in replay → an awaiter waiting for a terminal that is not in history or a delivery
     gate never released; check `ReplayDeliveryBarrier` and `switch_to_live_wakes_parked_awaiter`.
   - Live effect during replay → liveness read from the wrong place; check `StoreReplayState::is_live`.
   - Duplicate side effect → key derivation or acceptance ordering; compare keys across attempts.
3. Reproduce with a real reconstruction (`simulated_crash`, or executor drop + restart via
   `start_with_overrides`), injecting the failure at the exact window with
   `TestExecutorOverrides` — see `reference/testing-patterns.md`. Never a cursor reset.
4. Fix the recording/reconstruction bug. Do not add tolerance to replay.

Use the `testing` skill to run tests and `debugging-hanging-tests` for stuck runs.
