# Worker lifecycle

Rules for code under `worker/`. The `understanding-durable-execution` skill explains the
reconstruction path, invocation timelines and crash windows these rules protect.

## One reconstruction path

Suspend, interrupt, `Restart` (simulated crash), eviction, resharding and process loss all end
in the same place: the outer loop of `invocation_loop.rs::run` creates a new `Store`, runs
`prepare_instance`, replays, and publishes Live. Do not add a second recovery mechanism or a
lifecycle branch that assumes the previous `Store` still exists. Component revision, plugins and
metadata are fixed at instance creation; changing them means going through the outer loop, not
rewinding a cursor.

## Invocation acceptance and results

- An invocation is accepted only after its `PendingAgentInvocation` entry is committed
  (`enqueue_worker_invocation_admitted`). Never report acceptance to a caller — local or
  remote — before that commit.
- A webhook delivery or a promise send goes through `Worker::send_to_owner` only: it acquires the
  existing owner without creating it, and one status job (`StatusJob::AppendSend`) checks the
  webhook or promise record (`send_decision`), appends and commits with `CommitLevel::Always` before
  it answers. When the status after the send tracks the owner for recovery and the current status
  does not (`send_starts_tracking`), the job adds the owner to `RunningWorkers` before the append,
  so a crash after the commit cannot lose its start. A failed index write fails the send before
  anything is stored. The send runs in a `TaskScope` bound to the owner's `WorkerTasks`, so a
  deletion or a final retirement stops it before it stops the owner's oplog. Only after the commit
  is a running owner signalled or the start of a sleeping one requested, without awaiting it. The
  first send to a promise wins; a later send is `PromiseAlreadySent` and requests the start again,
  because the start of the first send can be lost after its commit. Recovery after a shard
  assignment also starts a suspended owner with a promise value after its `Suspend` entry
  (`AgentStatusRecord::suspend_index`). A never-live owner refuses a new send with `AgentNeverLive`.
  Unlike other admission, it does not refuse a failed owner: the send is kept, the owner is not
  started for it and stays failed. Recovery after a shard assignment does not start a failed or
  exited owner for a delivery or a promise value alone
  (`AgentStatusRecord::has_pending_work_to_recover`).
- A webhook delivery is deduplicated like keyed admission. Before the upload,
  `try_lookup_invocation_result` reads every result of the owner: a known invocation ID with the
  same request is `AlreadyAccepted`, and another request is an `IdempotencyConflict`. Then a
  never-live owner and the webhook's record on the repaired status refuse a new delivery, before
  the upload. The append job asks for a new lookup when the result generations changed, or another
  send stored the delivery, after it (`append_delivery_if_version`). When the job refuses a
  delivery or a promise value after its upload, fails before its append
  (`SendAppendError::NotStored`, such as a failed index write), or the lifecycle lock fails after
  the upload, the send deletes the upload (`Oplog::delete_raw_payload`). A failed append or commit
  keeps it (`SendAppendError::MaybeStored`), because its commit outcome is unknown.
- The status keeps only the open promises, the open webhooks, the closed or used webhooks with a
  queued delivery, and the queued deliveries, each in a split field of its own. A promise finishes
  at its first send, and a webhook when it is closed or used and no delivery of it is queued. The
  finished record moves to `AgentStatusRecord::finished_targets`, which keeps the
  `invocation_results.finished_webhooks_and_promises_capacity` latest ones of a durable owner. A
  send that the status refuses as unknown is answered from the webhook and promise index
  (`KeyValueStorageNamespace::AgentWebhookAndPromiseIndex`) when the status evicted a finished
  record. The index answers only when it covers the status and has its revert generation; an
  index that is still incomplete after one catch-up is a transient error, never `UnknownWebhook`
  or `UnknownPromise`. A catch-up that needs an entry the oplog no longer keeps fails as
  expired, because a fold from the retained start would miss the creation of a target.
- Dedupe by invocation ID before appending (`lookup_invocation_result` ≠ `LookupResult::New`
  returns the existing invocation). Same invocation ID = same invocation, never new work. The
  same raw idempotency key from another caller scope or for another operation is a different
  invocation.
- The append job (`state_actor`, `AppendAdmission`) decides admission after the dedupe, against
  the folded status, for a new method or tool invocation of a durable agent without `not_before`
  (`AdmissionPolicy::check_append` in `invocation_loop/admission.rs`). A request whose call tree
  (`InvocationAncestors`, persisted as `ancestors_here` in the fold) lists this agent and whose
  caller does not wait (`caller_waits` false: a trigger, `requires_own_record`) is appended on
  every agent and waits for its turn; it counts against the pending bound only when no listed
  invocation occupies the agent or is held. Any other such request is a `reentrant-call` on a
  serial agent. A request that lists an invocation held in an import
  (`ResidentWork::hold`, by the creating `upsert` while the target's constructor runs) is also
  a `reentrant-call`.
  On an agent that is not serial it is a `reentrant-call` only when its call tree occupies the
  agent (`ResidentWork::occupied_by`) and `would_wait` holds it behind the due entries ahead;
  otherwise it is appended and never counts against the pending bound. A listed invocation
  occupies the agent while it runs or settles here, and after its settlement while its background
  work has a host call, a timer or a host transfer in progress (`ResidentWork::begin_host_call`,
  from the Store's runtime observer). Work that waits only on in-guest state, or
  only for its own cancel request, does not occupy it
  (`RuntimeStore::next_transfer_waits_for_cancel`).
  A host call that replay repeats does not occupy it either: the marks are hidden from the
  installation of a replay generation until the primary cursor publishes live, which shows the
  calls that go on live and wakes the waits as a new call does. A never-live owner never shows
  them. Listed agent work occupies the agent while it runs (`ResidentWork::begin_agent_work`).
  Every other request gets `PendingBoundFull` when the due pending invocations reach
  `limits.max_pending_invocations_per_agent`; a schedule is never refused and accepted work is
  never removed. `Worker::await_reenters` applies the same rule to `await()` on a pending handle.
  An `await()` marks itself and checks in each generation that `observe_invocation_result` follows.
  The decision is made once, live, and stored as a refusal or an entry; replay never makes it
  again. The selection-time guard (`end_reentrant_pending_invocations`) ends a due entry that the
  loop finds still occupied when it selects `Idle`, with the `CancelPendingInvocation` and
  rejection `Error` pair, only when its own caller waits for it (the persisted `caller_waits` of
  the entry). An `await()` on its handle is a cycle only through the awaiter's call tree: the
  await is marked with that call tree before its own check (`AwaitedInvocations`), and the guard
  refuses that awaiter alone with `reentrant-call`, leaving the entry for its other awaiters.
  Background work can start a host call after a call from its tree is already pending: the busy
  period then stops for a new selection (`ResidentWork::next_host_call`), and an `await()` checks
  again. The call tree, `caller_waits`, `ResidentWork` and the marked
  awaits with their call trees are the only inputs; do not add another resident input or decide
  admission elsewhere. The loop's guard (`end_reentrant_waits`) reads no entry when none of them
  lists the agent (`PendingInvocations::any_lists_own_agent`) and no await is marked; the bound
  reads the due count from the pending list's summary (`PendingInvocations::due_count_reaches`).
- Successful completion appends `AgentInvocationFinished`, then waits for the state actor's commit
  receipt before notifying waiters (`on_agent_invocation_success`; failures go through
  `on_invocation_failure`). Durable agents use `CommitLevel::Always`, so the receipt follows
  storage. Ephemeral agents use `CommitLevel::Deferred`: the ordered writer handoff and receipt
  precede notification, without waiting for storage or the queued status fold (bounded writer
  backpressure may still wait). Do not weaken `Always` elsewhere; `DurableOnly` remains a no-op
  for ephemeral agents. A successful constructor and agent methods whose declared result type contains no stream record
  their result at the export's return and notify waiters then; a constructor error drains first,
  within the invocation and tail-work time limits, and takes its fatal path. Tool children
  settle before the result is recorded, and their failure fails the invocation. The invocation's
  background work (spawned guest tasks, active store tasks, retained durable calls) drains after
  the result until its own work ended (its export task group exited and none of its store tasks
  is active) or the agent is idle (D8), without the invocation or tail-work time limits; a
  guest task that waits only on in-guest state keeps the task group, so the invocation settles at
  idle; agent-level work and work that resumes after its own invocation settled do not hold it;
  tool children that the drain starts settle at its end (`end_tool_parent`), before
  `AgentInvocationSettled`, the hint the end of the drain appends
  (`invocation.rs::InFlightInvocation`). On a serial agent the serial gate then runs the
  Store until the agent is idle, live and in replay, and the next invocation starts only after
  that. On an agent that is not serial, invocations overlap in a busy period
  (`invocation_loop/busy_period.rs`, `run_busy_period`), live and in replay, and the busy period
  ends at idle: the last invocation in flight waits after its settlement until the agent is idle
  (`InFlightPhase::AwaitingIdle`) and ends at once while another one is in flight; on a durable agent,
  replay hands the invocations still in flight at the replay tail over to the loop's first busy
  period (`PreparedInstance::Ready`, `BusyInvocation::recovered`), which the loop drives before
  it first enters idle. Which pending invocation starts is the admission policy's decision
  (`invocation_loop/admission.rs`: arrival order, the running bound, the serial gate, a
  manual update only while idle, before every other invocation but the constructor, nothing
  while the constructor run has no result, and nothing during the pause of a due automatic
  snapshot, `SnapshotPause`); do not
  pick pending work around it. While a busy period lasts, resident requests that only read the
  Store run between its runs (`QueuedWorkerInvocation::waits_for_idle` is false for all but a
  guest snapshot); a guest snapshot and a pending update wait for its end, and nothing new
  starts while an update waits, so the busy period ends. An interrupt stops the busy period at
  its next run (`Stop::Interrupted`), also when every invocation waits on in-guest state, and
  nothing starts while it is pending. A snapshot load runs while the instance is prepared, before the
  loop selects work; keep it there, or give the policy a rule for it. When a due queued invocation is the loop's next work, `Settled` is not committed on
  its own: the next `AgentInvocationStarted` commit stores both (`defer_settlement_commit`), and
  the loop commits a deferred `Settled` itself before other work, before it waits for a command
  or a permit, and when it exits (`commit_deferred_settlement`). The start of the next
  invocation (payload hydration, scope card, instance lock) runs with `Settled` buffered and the
  status `Running`. Stream inputs do not delay the terminal: reads after the return are
  background work, and an input still open at the drain's end ends consumer-cancelled before
  `Settled`. Session completion waits for every input terminal, including forwarded inputs.
  Snapshot save and load (including a manual update's), oplog-processor
  batches and, on a serial agent, external-tool invocations keep the settled path: they settle their active
  durable-call work before their terminal (`tail_work.rs`) and write no `Settled`. Methods whose
  declared result type contains a stream keep the settled path on a serial agent; on an
  agent that is not serial they run in the busy period and record their terminal after their own
  work, the materialization of their result and the settlement of their own schema producers
  (`InFlightPhase::Draining`, `Materializing`), and write no `Settled` either. External-tool
  invocations do the same on an agent that is not serial: they run in the busy period under the
  running bound, and after the tool's body returned they wait for their own work, end their tool
  parent and record their terminal. Only snapshot save and load and oplog-processor batches run
  alone there. A
  failure during the drain never replaces the recorded result: a trap reconstructs under the retry
  policy, and an interrupt or suspension stops the agent until it resumes and reconstructs; giving
  up fails the agent and the queued invocations, an interrupt fails the queued invocations, and
  neither publishes a failure for the recorded one. A give-up during the drain records an
  exhausted retry state (`drain_give_up_retry_state`), and the result fold turns a successful
  result that settles into `InvocationEnd::BackgroundFailed` at that `Error` or at an `Exited`
  (`InvocationRequests::running`): a same-key lookup returns the recorded result with its
  `background_failure`, and a same-key `Await` refused because an invocation give-up failed the
  agent or the agent exited still returns the recorded success (a recorded failure keeps the
  refusal; a recovery failure is not a background failure). A retained
  resource can span invocations; its deferred destructor may wait passively across historical terminals and settlements, then repair
  under its original Start once a later invocation runs after replay becomes live. The repair
  stays its own invocation's work: it holds idle until its terminal is recorded, not the
  settlement of the invocation that runs. Hint entries such as streaming-session
  completion can follow `Finished` without another invocation.
- The start of an invocation marks the execution status `Running`
  (`ExecutionStatus::start_running`) after its `AgentInvocationStarted` and before it releases the
  instance lock (`Worker::start_pending_invocation`). A stop takes that lock, so it finds either
  an unstarted pending invocation or a running one, and a stop of a running one returns a
  receipt. Do not leave a started invocation `Suspended` until its body begins.
- Reads that require the completion's fresh status must use the state actor's FIFO status read; it
  waits behind the queued fold. The separately persisted status cache remains asynchronous.
- Status (`status.rs`) is folded from the oplog; caches and checkpoints are baselines, never a
  source of truth. Checkpoint only at clean boundaries. A terminal with `awaits_settlement` keeps
  the agent `Running` until its `AgentInvocationSettled`
  (`Settling` in `AgentStatusRecord::running`, the set of invocations that started and have not
  settled); lifecycle decisions that test for a running agent
  (interrupts, assignment recovery, retirement, the `Resumed` decision in `startup.rs`) must use
  the folded status, not the Store's record of the return.

## Eviction and retry

`EvictionClass` must never unload an actively executing worker or one holding non-durable
in-memory work. `RetryDecision` decides *when* to reconstruct, not *whether* state survives — a
scheduling-triggered unload must not become a guest-visible timeout, cancellation, failed
invocation, retry-budget charge or new idempotency key.

A failed agent recovers through `revert` or an automatic update; an update with
`disable_wakeup` only queues and starts nothing. A start that arrives after a failure is
published but before the failed generation stops finds the generation `Running` and only wakes
the exiting loop. The loop repeats such a start after the stop only when a start published its
resume after the failure decision (`record_failure_stop_decision`,
`restart_if_started_since_failure`), as `stop_suspended` does for a suspension. Do not start a
stopped agent because work is pending: only a requested start is repeated.

## Ephemeral agents

Ephemeral agents are fail-stop. Before an ephemeral instance runs guest code,
`Worker::begin_ephemeral_execution` commits a `Restart` entry under the instance mutex; the status
fold sets `ephemeral_execution_begun` permanently. Once it is set, `reconstructed_ephemeral` exists
only for observation and invocation result lookup, and the instance must never be started again
(`INACTIVE_EPHEMERAL_AGENT_ERROR`). The lifecycle holds this as the `Inactive` phase, which a failed
ephemeral start also enters; a durable agent's failed start stays a retryable
`Unloaded { startup_failure }`. The one exception is an agent that never began and still holds
its constructor reservation (`never_started_ephemeral_admission`): it may accept one method when it
has none yet, as when a schedule repair finds the target its first attempt created, and it may run
one accepted scheduled method cold. A scheduled ephemeral target is created at schedule time with
its `PendingAgentInvocation` committed. Before the deadline its start is `NotDue`; after token
cancellation withdrew its work it is `Withdrawn`. Neither runs guest code, and both fail queued
inspection requests instead of keeping them for a later start. An inspection (filesystem or wallet)
is refused, not started, on an unloaded ephemeral agent that has not begun and has no due method
(`ephemeral_inspection_may_start`): it must not use up a target whose schedule is still being
repaired. An outside caller that knows the target's ID can still start it in that window (create
with wait, resume, update); the scheduling caller then traps with
`INACTIVE_EPHEMERAL_AGENT_ERROR`. A start that arrives while a `NotRunnable` start stops is
restarted after the stop if the work became due.

## Entity scheduling

`OwnerExecution` (`instance/mod.rs`) is the single durable execution stream for an owner and all of
its entity Stores; `HostedInstance::invoke_scoped` runs one entity export and destroys its Store.
`EntitySlot` (`entity_slot.rs`) only registers active invocations and never grants execution.
`OwnerLane` (`owner_lane.rs`) holds only the owner's call graph: which invocation called which,
and which waits on which. It returns `WouldDeadlock` for a synchronous call back into a blocked
owner and never serializes bodies: filesystem-capable and incapable bodies start at their
acceptance and run at once, and the recorded order of their file operations makes replay
deterministic. Do not add a second scheduler or move admission into the slot.
`OwnerFileLocks` (`file_locks.rs`), also in `OwnerExecution`, holds the owner's `golem:file-lock`
locks: exclusive between Stores, granted in arrival order, and refused at once with `Cycle` when a
wait would close a cycle of lock waits. Only lock waits form such cycles, because a lock wait is a
synchronous import; keep waits on the call graph out of it.

## Cut points

Revert and fork retain the exact inclusive oplog prefix at the cut point. A retained `Start`
without its terminal uses ordinary incomplete-call recovery. A retained accessor `End` without
its `CompletionDelivered`/`CompletionDiscarded` marker uses replay-tail delivery. Outcomes beyond
the cut do not constrain these calls. `cut_point.rs` still rejects cuts splitting a remote-transaction
outcome; audit new paired constructs against that validation. A cut may fall inside an
invocation's drain, between its terminal and its `AgentInvocationSettled`; replay then reaches the
replay tail with the anchor open and settles it live. A revert of the last N invocations is
resolved to a cut before it stops the agent; after the stop, `append_revert` recomputes the cut
from the stopped oplog, skipping regions that earlier reverts dropped, and rejects the revert as
stale unless it equals the authorized one. A repeated dispatch of a resolution that already
applied (the last `Revert` drops everything after the cut, and no invocation that was queued
after it has started) succeeds without writing. An invocation that was queued before the `Revert`
and started after it is progress of the applied revert, not a new request.

A revert stops and retires the generation, also when it then rejects the cut, and only the
invocation loop runs durable pending work. So after the retirement the revert starts the
generation that replaces it when the status after the revert leaves work for it
(`AgentStatusRecord::needs_start`): a due pending invocation or a pending update, a promise
value sent or a cancel request recorded after the `Suspend` of a suspended agent, or an invocation
that is running or retrying at the cut. A failed or exited agent does not start for a webhook
delivery alone (`has_pending_work_to_recover`). Assignment recovery uses the same rule and
also restarts an `Idle` agent without due work. A revert does not start an ephemeral agent, an
`Interrupted` agent, or a never-live agent without a pending update. A rejected cut starts the
agent only when the revert stopped execution that was active or starting, or when a cancel request
was recorded after the agent's `Suspend` (`has_undelivered_cancel_request`), because the retiring
generation can have refused the start that the request asked for. Any other unloaded agent stays
unloaded. A revert refused before it stops the agent starts nothing.

A retired generation refuses to reserve or cancel an awaited call and to cancel an invocation,
because nothing starts it. An external cancel moves to the generation that replaces it
(`cancel_invocation_in_current_generation`), and the source sends a relayed one again.

The revert does not wait for the start. It first schedules a `ScheduledAction::StartPendingWork`
of the incarnation, then starts the successor in a background task and cancels the scheduled
start once the start request is decided. The task runs under the executor's shutdown boundary
(`InvocationLoops::spawn_background`), as the permit wait of a start (`WaitingWorker`) does:
executor shutdown cancels and joins it before it stops the state actors that it reads, and the
scheduled start retries a start that the shutdown cancelled. When that request fails, for example
because the successor's component metadata cannot be loaded or a later revert retired the successor first,
the scheduled start retries it. A deletion or a lost shard decides the start instead, and the
task logs that at debug level. Both starts use `Worker::start_for_pending_work`, which checks
`needs_start` under the startup instance lock with the status that the start reads. So neither
start resumes an agent that an interrupt stopped after the revert; do not schedule a plain
`ScheduledAction::Resume` for this, because its delivery resumes an `Interrupted` agent.

## Never-live agents

A never-live agent (`AgentStatusRecord::never_live`) starts only for a pending update and never
publishes Live. Do not add a start, wake or recovery path that skips `may_start()` or
`Worker::stop_marked_unless_update_pending`. No management read starts a never-live agent, also
while an update is pending: a file read and a listing read the filesystem snapshot that
`filesystem_snapshot_of_start` selects (`grpc/filesystem.rs::without_start`), and
`get_existing_running` refuses wallet reads and `Live` file reads and listings with
`AgentNeverLive` before `start_if_needed`. A never-live agent executes a durable call only if
its function type is `ReadLocal` and it is not `Custom` (`durable_host/never_live/mod.rs::admits`);
give a new function `ReadLocal` only if it writes nothing and reaches no peer. Every new guest import or host-side effect that has no durable call is
either a native peer boundary, which calls `refuse_native_peer_effect` before the native call,
or has no peer effect. Mark which in the change.
