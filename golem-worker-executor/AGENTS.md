# Worker Executor

Load the `understanding-durable-execution` skill before changing replay, oplog, host-call,
RPC, durable-stream, tool/entity, snapshot, or worker-lifecycle code. This file states the rules; the skill explains the
mechanisms, timelines and tests behind them.

- Before adding or changing colocated executor tests or runtime test hooks and instrumentation, load `writing-executor-tests` and follow `golem-worker-executor-tests/tests/AGENTS.md`, including its hook-exception rationale.

Keep `worker-executor-walkthrough.html` and the `understanding-durable-execution` skill aligned
with executor behavior changes in the same PR. Update affected explanations, diagrams and
interactive examples; preserve unrelated content and verify changed walkthrough sections in a browser.

## Axioms

1. **Replay is deterministic.** The guest is a deterministic function of its guest-observable
   host inputs, and every such input is recorded in the oplog. A replaying guest that asks for a
   host call different from the one recorded next has exposed an executor bug (missing recording,
   wrong reconstruction, wrong completion association). Fix the recording or reconstruction; never
   add tolerance (skipping, reordering, synthesized results, "stable IDs") to replay.
2. **The resident runtime is disposable.** `Store`, worker task, process, sockets, channels and
   subscriptions may vanish at any instruction boundary. Suspend, evict, reshard, restart and
   crash all reconstruct the instance from the oplog through the same path
   (`src/worker/invocation_loop/mod.rs::run` → `src/durable_host/recovery.rs::prepare_instance` →
   `replay`). Do not design feature-specific "safe to unload" gates; make every pending
   obligation durable or deterministically recomputable instead.
3. **Durable agent RPC is exactly-once per logical target invocation.** Caller attempts (replay,
   transport retry, individual call repair) share one idempotency key derived from the caller's
   invocation key and the durable call's own `Start` index (`derive_idempotency_key`);
   the target persists one invocation and one
   result. Attempts are not executions. A proof-bearing awaited read-only cache hit or coalesced
   follower records an `AwaitedRpcRecord::Observed` receipt with its exact output, not a separate
   invocation. Other observations return the shared cached result without a separate target
   invocation, result, or alias. A trigger admits with `requires_own_record`
   and skips the cache hit: its handle observes the target invocation by its ID, so the target
   must record it.

## Durable versus resident state

Authoritative: oplog entries and payloads, `PendingAgentInvocation` / `AgentInvocationStarted` /
`AgentInvocationFinished` / `AgentInvocationSettled`, idempotency keys and recorded results,
`Start`/`End`/`Cancelled` and `CompletionDelivered`/`CompletionDiscarded` markers,
`InvocationCancelRequested`/`InvocationCancelDelivered`, update and
snapshot entries, and status folded from the oplog. Derived and disposable: `Store` memory,
in-memory queues, caches, event subscriptions, spawned store tasks, sockets. Never let
correctness after a restart depend on anything in the second list.

A host resource drop that has no guest-observable result and no remote effect must not open a
durable call: the guest may release the resource at different points in different runs (garbage
collection, a heap restored from a snapshot). Delete the resident state and record a hint for
observability, as `wasm-rpc` and `span` drops do with `SpanClosed`.

A drop that terminates a real durable effect must preserve the operation's terminal, but must
never wait for recorded history on the guest thread or in a cleanup drain. Defer replay waits
under the resident runtime's task ownership. Missing terminals may continue live only at the
natural replay tail. A changed disposal time does not permit changed guest reads, completed
effects, call identities, or terminal kinds.

## Invocation settlement

The result of a successful constructor and of an agent method whose declared result type contains no stream is recorded
(`AgentInvocationFinished` or `AgentInvocationFailed`, with `awaits_settlement`) at the export's
return, when the guest calls `task.return`. A constructor error is not recorded at the return: its
background work drains first, within both `max_invocation_duration` and
`tail_work_settle_timeout`, and the error then takes the constructor's fatal path with no
`awaits_settlement` terminal. Tool children settle before the result is recorded, and their
failure fails the invocation. The background work
of that invocation (spawned guest tasks, active store tasks, retained durable calls) then drains
until its own work ended (its export task group exited and none of its own store tasks is
active) or until the agent is idle (D8, `RuntimeStore::idle_or`), bounded by neither
`max_invocation_duration` nor `tail_work_settle_timeout`; a guest task that waits only on in-guest
state keeps the task group, so its invocation settles at idle. Agent-level work and work that
resumes after its own invocation settled never hold another invocation's settlement; tool
children that the drain starts settle at its end (`end_tool_parent`), before
`AgentInvocationSettled`. The end of the drain records the
hint `AgentInvocationSettled { invocation_id, consumed_fuel }`. On a serial agent the serial gate
then runs the Store until the agent is idle, and only then does the next invocation start
(`worker/invocation.rs::InFlightInvocation`, `continue_at_return`). On an agent that is not
serial (`serial = false`), the invocations that record at the return overlap in a busy period:
each export runs as a task of the Store, and one run of the event loop drives all of them until
one reaches its next phase (`run_busy_period`, `worker/invocation_loop/busy_period.rs`), with no
serial gate. A new invocation joins while others are in flight only where the guest blocks: the
loop runs the Store until the first blocked poll (`run_until_guest_blocks`, which consumes that
block's edge) before it records the `AgentInvocationStarted`, so a start is one async event per
block, like a completion, and a guest that only yields, or that waits in a synchronous call,
delays it. The busy period ends at the
agent's idle: the last invocation in flight waits after its settlement until the agent is idle
(`InFlightPhase::AwaitingIdle`), as the serial gate does, so agent-level work and work that
resumed after its invocation settled run without another invocation, and their entries lie
before the next start; while another invocation is in flight it ends at once. Between the runs
of a busy period, resident requests that only read the Store run; a guest snapshot and a pending
update wait for the period's end, and nothing new starts while an update waits. From its
acceptance a manual update holds every other invocation but the constructor, until the agent is
idle or the drain times out (`Worker::expire_update_drain`, which starts an unloaded agent to
find out whether work outlived its invocation). The drain of an agent that does not
run starts at the next instance start when the update was accepted with `disable_wakeup`
(`Worker::follow_update_drain`), which stores the deadline as an `UpdateDrainStarted` entry. An
automatic snapshot that is due at the same idle runs after the update. One that is due
while the agent is busy holds admission too, at most for the idle admission pause
(`admission.rs::SnapshotPause`). An interrupt
stops every invocation of the busy period at its next run, also when each one waits on in-guest
state. Stream inputs do
not delay this terminal. Input reads after the return are background work. An input still open
at the end of the drain ends consumer-cancelled before `AgentInvocationSettled`; session
completion waits for every input terminal, including forwarded inputs. Snapshot save and load
(including a manual update's), oplog-processor batches and, on a serial agent, external-tool
invocations keep the settled path: their terminal comes after their work, and they
write no `AgentInvocationSettled`. Methods whose declared result type contains a stream also
record their terminal after their work and write no `AgentInvocationSettled`. On a serial
agent they keep the settled path, which runs the Store until every guest task exited. On an agent
that is not serial they join the busy period: after the export's return the invocation waits for
its own work (its export task group, which holds the guest tasks that produce its streams, and its
own store tasks) or the agent's idle (`InFlightPhase::Draining`), materializes its result in its
streaming session (`InFlightPhase::Materializing`), settles its own schema producers
(`InvocationStreams`, in its `InvocationExecutionState`) and then records its terminal. Its replay
reads the terminal at the same point (`TerminalRead::AfterOwnWork`), while the
other invocations keep replaying. External-tool invocations of an agent that is not serial join
the busy period the same way and count against the running bound: the task that runs the tool's
body is a Store task under the invocation's own attribution, and after the body returned the
invocation waits for its own work (`InFlightPhase::Draining`), ends its tool parent and then
records its terminal; it writes no `AgentInvocationSettled`. Snapshot save and load and
oplog-processor batches still run alone: admission waits for the end of the busy period before
them (`AgentStart::WaitsForIdle`).

A method whose declared result type contains a stream records `AgentInvocationReturned` with
the value and its bindings in the same batch as its `StreamRegistered` entries. This includes
an `option<stream>` that returns `none`, with no bindings. Its successful terminal holds
`FinishedResult::Returned` and refers to that entry; the terminal of a scalar result holds
`FinishedResult::Payload`. The callee writes no session `RemoteResult`. Cancellation or
failure after an early return preserves the early value, but lookup reports completion only
after a terminal. RPC caller journals and entity-attributed tool sessions retain their
`RemoteResult` records. RPC and component-tool terminals refer to that journal entry when it
exists and carry an inline value otherwise. Replay resolves the reference; the public oplog
shows the stripped value. A tool session has a `Local` key but is not an agent invocation's
result; an agent invocation return must have no entity attribution. The outer native-tool
client session also has an unattributed `Local` key: its prepared target is `ExternalTool`,
not `AgentMethod`. It writes `RemoteResult` after the native entity terminal, so that terminal
stays inline.

- **Replay** consumes the terminal at the return, where the live run wrote it. The invocation's
  replay anchor stays open until its `AgentInvocationSettled` or the replay tail, so its
  `Start`/`End` entries may follow its terminal; abandoned-`Start` and closed-anchor checks run
  when the anchor closes. On an agent that is not serial, replay runs the same busy period:
  it starts each recorded invocation at its `AgentInvocationStarted`, drives the invocations in
  flight in one event-loop run until the next `AgentInvocationStarted` is at the cursor's head
  and then until the guest blocks, and on a durable agent hands the invocations still in flight
  at the replay tail over to the invocation loop (`PreparedInstance::Ready`), once no
  filesystem call holds a lease. File streams lease only while an operation runs and take the
  Store's current generation handle at each operation, so a stream that replay opened does not
  delay the hand-over and keeps working after it. The replay
  tail counts only when nothing consumed is still on its way: no entry waits buffered at the
  head, no guest delivery of a consumed entry and no read of an invocation terminal is in
  progress (a terminal read also consumes the hints after the terminal, so an invocation handed
  over before it received its terminal would record its `AgentInvocationSettled` again). On a
  serial agent, replay runs the Store until the agent is idle after each
  `AgentInvocationSettled`, before it reads the next `AgentInvocationStarted`, as the live serial
  gate does, so the entries of work that outlived the settlement replay in place.
  Background work can continue live at the replay tail once that terminal is read, before the
  result is recorded. The consumed terminal still decides the result: a Store that switched to
  live in between records no second terminal.
- **Authority ends at the return.** The final outcome hides the lent scope card from every host
  call made after the return: such a call can neither lend nor derive from a handle to that card
  or to a card derived from it. A call made before the return keeps its admitted authority across
  awaits and store tasks. Attribution (`invocation-id()`) stays the method's, and the card stays
  installed until the drain ends.
- **Failures after the result** never replace it. A trap during the drain is retried by
  reconstruction under the retry policy; an interrupt or suspension stops the agent as it does
  during the method, and the resumed agent reconstructs. Replay consumes the recorded terminal, so
  the method does not run again. Giving up fails the agent and the queued invocations but publishes
  no failure for the recorded one; an interrupt also fails the queued invocations. A give-up of the
  primary Store records an exhausted retry state, so a successful result that settles becomes
  `background-failed` (`InvocationEnd::BackgroundFailed`, folded from that `Error` or an
  `Exited`; no new oplog entry). A same-key retry or lookup returns the recorded result with its
  `background_failure`; RPC callers get the plain result. A recorded method failure stays
  `failed`, and a later `AgentInvocationSettled` of the invocation keeps `background-failed`. A rejection
  trap (`PermissionDenied`, `InvalidRequest`) after the result is an ordinary trap of the agent.
  A pending interrupt, restart or suspension can settle an already-recorded live result without
  driving the Store only when its own work ended, all its durable calls ended, no tool child is
  registered (including provisional children), and its stream session is absent or finished.
  Uncertain proof and unfinished sessions take ordinary reconstruction or ephemeral fail-stop.
  Never infer natural completion from task-group retirement after a poisoned Store drive.
  Commit the settlement before honoring the stop, without selecting new work or running the
  serial idle gate. A completed ephemeral method archives normally. A completed ephemeral
  constructor keeps its result, but discarding its Store fails the pending method through the
  ordinary fail-stop path; it must not leave an executable owner for warm resume.
- **Session failure** is decided in `on_invocation_failure` after all trap conversions. Durable suspend and restart leave the session open, including failures while recording completion. Ephemeral suspend and restart become invocation errors; session observers read the recorded failure. A user interrupt finishes with its interrupt kind. Jump and shard loss write no session terminal. Retry teardown passes no session.
- **A trap stops every running invocation.** On an agent that is not serial, a trap stops every
  invocation in flight and all background work, and the retry policy applies to the agent: each
  invocation without a result shows `retrying`, and a give-up fails each of them with the trap and
  makes each recorded success `background-failed`. The `Error` names the invocation whose code
  trapped when Wasmtime reports its task group (`TaskGroupHook::handle_trap`,
  `InvocationAttribution::trapped`), and no invocation otherwise; its retry point is the
  `AgentInvocationStarted` of the oldest invocation in flight, so all retries of the agent count
  against one retry state. A rejection still names only its own invocation, and an in-function
  retry stays the retry of its own call. The schema producers of every invocation in flight settle
  with the trap (`Invocations::settle_producers`).
- **Read-only strictness** of a read-only method lasts through its drain: background work that
  attempts a write side effect (`WriteLocal` or `WriteRemote`) traps with `ReadOnlyViolation`
  after the result, which fails the agent without replacing the recorded result.
- **Status** stays `Running` from a terminal with `awaits_settlement` until its
  `AgentInvocationSettled` (`Settling` in `AgentStatusRecord::running`), so interrupts, crash
  recovery and shard assignment treat a draining agent as running.
- **The `Settled` commit** of a live durable invocation whose next work is a due queued
  invocation is left to the `AgentInvocationStarted` commit of that invocation, which stores both
  entries with one status fold (`Worker::defer_settlement_commit`). The invocation loop commits a
  deferred `Settled` on its own before other work, before it waits for a command or a permit, and
  when it exits; a failure of the next invocation before its start commits it before it reads the
  retry state. The start of the next invocation (payload hydration, scope card, instance lock)
  runs with `Settled` buffered and the status `Running`. `Settled` is committed on its own when
  nothing is queued, for ephemeral agents, at the replay tail, and before resident work, an idle
  turn or a pending update.

## Invocation cancellation

Cancelling a started invocation is cooperative. It never aborts guest code or a host call in
flight. A pending or scheduled invocation is withdrawn instead (`CancelPendingInvocation`,
`InvocationEnd::Withdrawn`), except the pending method of an ephemeral target whose execution
began, which gets a request like a started invocation.

- **Acceptance.** `Worker::cancel_invocation` decides under the instance lock
  (`CancelInvocationOutcome`). An invocation that executes, or whose background work runs
  (`RunningInvocation::accepts_cancel_request`), gets one `InvocationCancelRequested`, also when
  several requests race. An invocation whose background work was given up, or an agent that runs no
  more code (`runs_no_more`), answers `NotPending`. A request after `AgentInvocationSettled`, or
  after a terminal that no settlement follows, changes nothing.
- **Registry.** `worker/cancel_requests.rs` holds the committed requests for every Store of the
  worker. Add a key only after its entry is committed, so guest code never observes a request that
  the oplog does not hold. Seed it once from the loaded status. It drops a request at the
  settlement of its invocation, so the late work of a settled invocation reads
  `ReplayState::cancel_requested_before_settlement` instead, which follows the oplog order.
- **Delivery.** Guest code observes a request only through `is-cancel-requested` (a durable
  `ReadLocal` read) and the `cancel-requested` future. The producer of that future drives the
  delivery (`durable_host/cancel_delivery.rs`): live, at a guest block that no import holds, it
  reserves `InvocationCancelDelivered` and resolves the future in the same poll; replay resolves it
  at the recorded marker. The marker is a delivery boundary, like `CompletionDelivered`. Closing
  the invocation's entry closes the delivery under the marker's lock, so no marker follows the
  settlement. The wait for a request is passive: a pending `cancel-requested` read never holds back
  settlement or idle. A committed request that a guest task waits for reaches the task before the
  invocation settles at idle (`CancelDelivery::must_deliver_before_settlement`). An undelivered
  request holds back automatic suspension (`CancelDeliveryHold`) and resumes a suspended agent.
  After a restart the delivery takes the Store live at the replay tail itself, because the guest
  can wait only for the request and make no other host call.
- **Outcome.** Guest code ends the invocation as cancelled by returning `agent-error.cancelled`.
  The live write records `AgentError::Cancelled` only when a request of the invocation is
  recorded, and `unrequested_cancel_failure` otherwise; replay accepts either recorded form,
  because the registry no longer holds the key of an ended invocation. A cancelled failure is never
  retried, and a later give-up leaves it `cancelled` (`InvocationEnd::Cancelled`). Code that catches
  the request and returns a value completes.
- **RPC drop.** A durable source binds the exact dispatch before sending it. The source actor registers persistent cancellation recovery membership before committing `Cancelled` with its binding pointer. Both drop drains retain that original receipt; settlement waits for the durable intent, not the target reply. Recorded replay terminals and structural teardown create no new cancellation. Ephemeral sources retain best-effort cancellation, and unbound stream cleanup remains separate.
- **RPC recovery.** The executor supervisor discovers exact source incarnations independently of guest traffic, settlement, `RunningWorkers` and Store restoration. Retain pending source actor receipts across scans, without holding external-I/O capacity or submitting replacement jobs. Existing-source registration, acknowledgement and fresh removal use the source actor and shared recovery guard through backend retries. Stale-incarnation cleanup uses the same guard and authoritative identity checks; lookup errors preserve membership. A recognized definitive target disposition, including `TargetGone` for an authoritatively absent bound incarnation, permits an exact durable acknowledgement; a missing or ambiguous reply leaves the intent pending. Epoch-fence both oplog writes and membership mutations. Keep source authority validation shared by direct and remote RPC, and serialize target cancellation with admission.

## External effects

Tool isolation is limited to the fixed Wasm instruction-trap allowlist and uncaught Wasm
exceptions in `worker/invocation.rs::permanent_tool_guest_trap`. A trapped tool records
`body_execution: Trapped` with `RemoteInternalError`; typed quotas, policy exhaustion,
`WorkerOutOfMemory`, infrastructure and lifecycle failures retain owner recovery even when
their retry decision is exhausted. Destroy the physical Wasmtime Store but retain its original
`Ctx` for cleanup. Independent supervisors settle failed parents and cancel their descendants
without replacing selected outcomes or cancelling unrelated siblings. Replay re-executes trapped
bodies and their recorded host calls to rebuild shared filesystem effects and partial stdout,
then validates the exact terminal and descendants; completed external effects are not repeated.
Stream completion is independent of the structured result: an already-completed stream stays
completed. Allocation-dependent `memory.grow` backing refusal returning -1 and leading to panic
is a separate, preexisting nondeterminism limitation, not a universal isolation guarantee or a
reason to introduce fork/snapshot recovery.

Recovery repairs an incomplete durable call at its own `Start`; it does not restart a group of
completed effects. SDK sagas compensate completed steps and loop in guest code, appending new
calls without deleting history. A deterministic guest trap fails the invocation; it is not a
saga retry signal. Nonresumable handles report typed loss after reconstruction, so the application
must explicitly reopen and initialize a session. Loss does not prove that an earlier write failed.
Host HTTP transport, status-code and body-resumption retries remain host responsibilities. HTTP
uses Preview 3; the Rust SDK provides `golem_rust::http`. Preview 2 HTTP is not supported.
Guests cannot disable durable recording, open atomic regions, or get/set an execution cursor.
External operators can revert or fork at validated cuts. `oplog-commit` remains a replication
barrier, not an external transaction commit or an undo operation.

Golem itself enforces exactly-once for durable agent RPC and for oplog-processor plugin delivery
(`services/oplog/plugin/mod.rs`: batch keys from `oplog_processor_idempotency_key`, checkpoints in
`AgentStatusRecord.oplog_processor_checkpoints`). Ephemeral targets are fail-stop (accepted work is
not re-executed, but completion is not guaranteed). For external peers the crash window between
the effect and its `End` entry is ambiguous, so exactly-once depends on the peer honouring an
idempotency key: outgoing HTTP requests carry an `idempotency-key` header derived from the call's
durable position (`http/policy.rs`, on by default unless the guest set its own), and guests can
mint keys with `golem:api/host.generate-idempotency-key`. Peers without such support get
at-least-once in that window. Choose the `DurableFunctionType` of a host call by whether
re-executing it after a crash is safe.

## Changing oplog shape

A new or changed `OplogEntry` requires updating, in the same change: `is_hint()` classification,
the WIT `oplog-entry` / `public-oplog-entry` variants in `wit/deps/golem-1.x/golem-oplog.wit`
(the `oplog_macro` binds `wit_raw_type` / `wit_public_type`; load `modifying-wit-interfaces`),
replay claims (`src/durable_host/replay_state/claims.rs`), the replay cursor's invocation
anchors when the entry can appear between an invocation's terminal and its settlement
(`src/durable_host/replay_state/cursor/`), cut-point validation
(`src/worker/cut_point.rs`), status folding (`src/worker/status/`), public oplog rendering, and
a test that restarts a worker across the new entry.
