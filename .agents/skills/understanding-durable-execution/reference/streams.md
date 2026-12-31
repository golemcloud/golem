# Streaming invocations and durable streams

Detailed mechanics behind the "Streaming invocations" section of `SKILL.md`. Paths are relative to
`golem-worker-executor/src/` unless stated.


A streaming RPC is an ordinary durable RPC whose method signature carries input or output streams
(`remote_method_uses_streams` in `durable_host/rpc/values.rs`). Live streams require
invoke-and-await: `trigger` and `schedule` reject a streaming method with
`RpcError::ProtocolError` before they open a durable call.

### Identity

Streaming RPC derives its child invocation key from the caller invocation key and the exact
physical `Start` index. Incomplete-call repair retains that `Start` and reuses the key for both
the persisted request and dispatch metadata. A new guest-code saga attempt appends a new call.

The durable session descriptor compares semantic execution configuration, with environment entries
encoded in key order. Retry tracing does not change invocation identity; the target retains the
first accepted invocation's tracing context. The streaming `Start` persists the original logical
origin and every retry, replay, or caller fork reuses it; physical ownership changes do not rewrite
the logical RPC origin. Stream identity is compared through owner-relative bindings separately
from the invocation descriptor. A same-origin retry with a reissued caller-owned handle joins the
first acceptance; it does not replace the accepted input binding, even when the attempt ID survived
the cut. Foreign handles unrelated to the caller still require exact identity.

For an external tool start, admission compares the environment overlay against the retained
invocation request while holding the worker lifecycle lock. A start prepared before another start
committed the session still gets an idempotency conflict if its overlay differs. Map order does not
affect equality.

Method Pending and Started payloads retain the original `AgentMethodInput`, not a replacement
execution value. Request equality uses that input. HTTP routes decode with their deployed compiled
schema and dispatch Native values; public JSON is decoded with the loaded Store's schema. Native
values retain explicit stream paths and ordinal placeholders, never live endpoints. The Store
validates the resulting input against its selected method. Prepared contributes endpoints and element
fingerprints only: its scalar values never replace the original request. Native and public JSON
bindings follow request-local traversal order, including Native values encoded by HTTP routes.
Execution does not reinterpret HTTP strings or reorder deployed arguments. Incompatible element schemas or unused bindings
fail reconstruction. An automatic update uses its candidate Store; reconstruction does not pin
the previous method schema to make the update succeed. The start hook's secret-hold check inspects
the lowered execution value before guest effects. Public method diagnostics project the original
input without component metadata, retaining rejected JSON fields while redacting native host
capabilities in a typed SchemaValue field.

Method acceptance commits the original `PendingAgentInvocation` and schema-independent `Attached`
together. Attached retains public session identity, expiry, authority, execution configuration and
transport correspondence; no revision or stream element schema is selected yet. The loaded Store
decodes and validates the method, including secret-hold checks, before committing registrations,
foreign-input `TopologyPrepared`, `Prepared` and `AgentInvocationStarted` in one batch linked to
that Pending entry. Only after commit are endpoints published and readiness sent. Queued resumes
use Attached and the existing attachment epochs; slot operations wait for preparation instead of
guessing a revision. A fork target's session has no preparation of its own: its slot operations
resolve against, and wait for the preparation of, the copy of the source invocation that
`ExportForkInitialized` names (`stream_session_content_key`). A same-origin observer is accepted
against the retained request and authority before waiting for readiness, so an execution rejection
remains an accepted invocation's failure.
External tools retain their descriptor-based preparation path. Remote attachment prepare/activate
runs after preparation commits; recovery uses that topology evidence without replacing the original
request or input bindings. Resume serialization follows producer admission, session lock, then
worker instance lock; the instance guard remains held through the resume commit.

Dropping an unfinished awaited streaming RPC also terminalizes its open caller-owned
`AgentHostedInput` streams, including a drop before target acceptance. The producer checks
both handle ownership and the RPC session key; forwarded foreign inputs are not cancelled.
An existing terminal is preserved. This lets input producer tasks settle even when the remote
invocation was never accepted, so best-effort remote withdrawal cannot leave local tail work
waiting on an orphaned input (`durable_host/rpc/invoke_and_await.rs`, `PendingWithdrawal`).
The withdrawal is armed before the call maps its inputs. Binding goes on when the call is dropped,
so `cancel_unbound_rpc_inputs` waits for `StreamSession::input_binding` before it reads the
mappings. `input_binding` is taken before producer admission and the session lock, and the withdrawal
releases it before it asks for admission. A replayed drop withdraws the inputs that the call bound again in the same way.

An exact-prefix fork retains the remote invocation key and the original logical streaming origin.
The original caller and fork therefore join one target invocation, keeping the first accepted
input bindings. Transport slot IDs, schemas, execution configuration and authority must still
match. Unread received inputs can be forwarded directly as their existing foreign handles; the
forwarding path performs no eager read or ownership conversion.

Over remote RPC, a joined-origin caller receives `InvocationAccepted.joined_origin_observer`
without an attachment ID, attempt ID, or epoch authority. It observes the persisted `Result`
and `Finished`; result handles are read through the ordinary offset-based stream reader, not
through output frames on this invocation transport. A persisted result precedes a later failed
terminal, while a failure before any result is delivered without waiting for guest completion.
An observer can read accepted work after the worker fails; the same-key lookup does not start
the failed runtime. A fresh invocation still fails the worker health check, and the persisted
descriptor and origin remain mandatory for joining.
Observer disconnects and invalid controls cannot detach or finalize the original attachment.
A lost observer response retries the retained `Start`, never `ResumeAttach` as the original
caller.

Dropping an RPC output reader cancels the source only for the initially accepted physical
caller. The producer derives that caller from its existing `Prepared` execution configuration,
not the logical origin or the consumer's fork marker. Other consumers, including forks and
downstream agents receiving a forwarded output, finalize only their own attachment. The
producer's registered role distinguishes these outputs (including nested outputs) from ordinary
agent-hosted inputs, whose cancellation is unchanged. A fresh RPC made by a fork therefore still
has normal source cancellation. Existing consumer intents and applied receipts recover this
operation; a `ConsumerFinalized` record can tombstone an absent attachment slot so inherited
pending intents converge without a source terminal or a late same-epoch attachment activation.

Staged oplogs use a hidden indexed-storage namespace and a standalone primary actor, without
visible oplog caches, archives or session indexes. Publication atomically moves a complete
committed stage into an absent primary key. The primary key survives archival even when empty;
only agent deletion removes it, so archival cannot let another fork overwrite an existing agent.
SQL stores this key-existence fence separately from oplog entries, under a hidden namespace.
Initial primary creation and staged publication atomically claim that fence. Staged payloads
belong to the final target; discarding a losing stage never deletes the target's payload namespace.

Fork publication commits the exact prefix, `ForkCut`, and any synthetic guest result before
exposing the target. The immutable marker binds the source generation, cut and request kind;
retries reconcile it even if the target has advanced. Guest `fork()` allocates the child's ID with
`AgentId::allocated` from the source and the durable call's idempotency key derived from its own `Start`.
The recorded `Start` anchors both the key and the pre-call cut, so
skipped log hints cannot change either. A crash after child publication but before the caller's
result resumes the same child; independent siblings without a key cannot collide.
Tests: `guest_fork_retries_same_child_after_crash_before_caller_result`,
`guest_fork_same_key_on_unkeyed_siblings_creates_distinct_children`.

Export forks use the same publication path (`services/worker_fork/export.rs`). The gateway maps
`{base}/forks/{fork}/invocations/{session}/streams/{slot}` to a fork agent at `AgentId::durable_stream_fork` and
routes creation to the source executor. The executor pins one committed source horizon, resolves
the opaque cursor plus message/byte sub-offset, and validates the cut against
that horizon's skipped regions. JSON sub-offsets count flattened messages; binary sub-offsets
cannot cross the next append boundary. A terminal cursor retains its physical position, while
the selected stream's continuation starts open unless the create request closes it.
If the cut precedes execution, the export fork retains its selected queued invocation and any
pending constructor. Unrelated queued invocations and updates are cancelled as in ordinary forks.

Forks copy ordinary oplog history and append `ForkCut`. Export forks additionally append
`ExportForkInitialized` before staged publication; it records the exported public ID, the fresh target
invocation key, the source invocation, request hash and expiry policy/deadline. The cut marker identifies
the retained prefix and clips stream state at that boundary; it resets live controls and stores the
creation receipt. It carries no handle aliases or terminal-authorship mappings. Copied item offsets
remain ordinary copied history, while later source writes are never inherited. Revert appends an
adjacent `Revert` and self-targeted `ForkCut`, raises the generation/epoch floor to fence every old
handle, drains the old producer, then refolds and reconstructs through the ordinary worker lifecycle.

Session control and topology recovery caches that encounter a committed cut in their suffix reload
the authoritative session index, discarding pre-cut cached state. An uncommitted marker fails closed
instead of repeatedly loading an index that cannot yet cover it.

The worker's post-publication stream reconciler uses the committed in-memory status tip as the
topology suffix boundary. After recovery leaves no unfinished work, the task parks on
`DurableStreamStore::session_records_changed`, including when healthy active attachments exist.
First producer load wakes a worker with no prior stream history. Committed session mutations and
stream terminals wake recovery only after their commit callbacks finish publishing worker status;
ordinary producer items do not. This lets a forwarded input's terminal complete a deferred session
without a periodic check. Failed or unfinished recovery retains timed retries, but stale attachment
bookkeeping without demand is deliberately lazy. Deletion reconciles before deciding dependencies.
A read with exact committed Active consumer authority can repair a producer left Prepared by a lost
activation RPC; an already-active read stays on the read path. No new storage transaction or global
cleanup enumeration is implied by these resident wakeups.

A repeated `Start` for a retained session reports the current epoch, even after a resume or revert.
It does not reactivate foreign bindings when its original attempt no longer owns the attachment.
Remote RPC uses a revoked acceptance for an explicit `Resume`; if still attached, it tries
`Takeover`, allowing one switch back to `Resume` if the old transport detached in between.
Ambiguous transport loss repeats the exact pending attempt; other definitive rejections are
returned. These operations retain the invocation key and enforce existing attachment authority.

An agent-owned output on the original callee remains attachment-gated after revert. On a fork,
the prepared callee fingerprint differs from the new owner: output materialization drains into the
fork's own oplog without waiting for the original consumer to attach. It grants no inherited
attachment authority and does not reactivate the source's topology.

When the retained history ends at `AgentInvocationStarted`, `replay` completes the
guarded replay-to-live transition before entering the guest. It invokes the guest without pending
admission to reuse that start record, but publishes stderr and handles traps as live execution even if
the guest makes no positional host call. Cursor exhaustion alone does not publish liveness.

The export creation receipt also records the original request, resolved anchor and initial-body
hash. Retries use that receipt before consulting the source, so source advancement, expiry, deletion
or a later tombstone cannot hide an already-published target or move a default-tail cut. Initial
content is schema-validated and committed in the hidden stage.
Byte-limit failures precede quota reservation. The source commits `ExportForkAdmitted` under the
existing worker instance lock before publishing the target. Its chosen cut and quota charge are
folded into `AgentStatusRecord.export_fork_admissions`; losing cached status cannot erase them.
The immutable `Create.instance_id` excludes copied ancestor admissions even when a fork reverts
before its creation marker. Explicit reverts discard deleted admissions.
Retired owners and failed status reconstruction reject admission. A read-only precheck rejects
exhausted budgets before copying; no separate admission KV ledger exists.
HTTP stream responses expose no fork headers; Golem's session manifest exposes provenance.
Tests: `exported_fork_initial_content_and_receipt_survive_lost_resume_response`, the custom-API
fork tests, and the CLI `reference_client_export_protocol_compatibility` scenarios.

The target is pinned by the fingerprint the client recorded (`recorded_target_fingerprint`), or
by the recorded preparation of an ephemeral target: `AgentFingerprint`
(`golem-common/src/base_model/worker.rs`) is minted once at agent creation and stable across
restarts, so a deleted-and-recreated agent with the same `AgentId` is a different producer.
For an ephemeral target, the first live preparation after the caller's `Start` commit uses
`KnownFresh` with the call's derived idempotency key. Preparation validates the key-derived
target ID and skips the creation-time existence lookup. Both remote routing layers
downgrade preparation retries to `MayExist`; replay repair also prepares with `MayExist`.
The subsequent streaming invocation always uses `MayExist`, since preparation has already
created the target whose fingerprint it carries. No second fresh creation is authorized.
Attachment probes resolve each owner's actual agent mode and inspect that mode's session
and consumer journals. Ephemeral owners retain the same fingerprint, epoch, mapping and
cancellation authority checks as durable owners; attachment authorization never restarts them.

### Public session identity and expiry

The custom HTTP API's public session ID is the invocation's idempotency key, scoped to its route.
The invocation ID is `InvocationRequestKey::RouteSession { scope: route scope, key: session ID }`
finalized with the agent ID, the agent's fingerprint and the method, for durable and ephemeral
agents alike (`Worker::public_stream_session_key`). No projection maps a session ID to its
invocation: every request derives the ID again and reads `DurableStreamSessionStatus`, which holds
the public session ID, the route scope, the expiry policy and deadline, and `expired`. Another
route, another method, an agent fork and an agent deleted and re-created at the same ID each derive
another invocation ID, so a source agent's inherited sessions are unreachable on a fork. A fork
export target derives its key the same way, from the public session ID on the fork agent.

An expired session stays expired. `begin_stream_session_creation` refuses a creating request for it
with `IdempotencyKeyExpired`, also after a cold reopen, because the `Expired` record is in the oplog.
The HTTP edge answers `409 idempotency-key-expired`. Every other request answers as for an unknown
session, and nothing starts a second invocation under the same derived key, apart from
a revert that removes the original invocation.

The worker service repeats a creation whose answer it lost with the same attempt ID. The retained
attachment holds the attempt ID of the creating request, so `create_stream_session` reports
`replayed` only when another request created the session, also after a restart.

`ExpiryRefreshed` durably advances a sliding deadline; `Expired` sets `expired` on exactly the
status whose deadline it expected and triggers stream cancellation. Every scheduled
`ScheduledAction::ExpireDurableStreamSession` carries the agent fingerprint, invocation key and
expected deadline. Delivery is `Stale` if any fence changed, `Early` if the clock has not reached
the expected deadline (and is rescheduled), `Applied` when it appends expiry, and `AlreadyApplied`
when the status is already expired. Lazy admission performs the same fenced transition, so
scheduler delay does not let an expired session admit work.

To bound oplog and scheduler growth, a sliding touch is coalesced until it extends the current
deadline by at least 10% of the TTL. A new origin GET and an accepted or duplicate external append
are touches. HEAD, a repeated PUT of an already-live session, continuation reads used by long-poll
and SSE, and bytes produced by the agent are not touches. Consequently “idle” means no new touching
request; bytes received on an already-open SSE connection do not keep the session alive.

### Two durable journals

Only these are authoritative:

- The **producer's own oplog** holds `StreamRegistered`, `StreamItems` and
  `StreamTerminal` (`DurableStreamStore::{register, write_items, end, cancel_open}` in
  `durable_host/durable_stream/mod.rs`). Registration defines `LocalStreamId(registration_index)`;
  later records name that owner-local ID. Each `StreamItemsRecord` carries `first_sequence` and
  per-item `StreamOffset { oplog index, sub_index }`. Records are committed
  first and only then published to `DurableLiveStreamBus` (`durable_host/stream_bus.rs`), which is
  documented as a "bounded live-tail optimization for events that have already committed to the
  producer oplog": losing the bus, a reader or a socket loses nothing.
- The **consumer's `StreamSession` journal** (`StreamSessionRecord` in
  `golem-common/src/base_model/durable_stream.rs`) records bindings plus
  `ConsumerItemValue`/`ConsumerTerminal` and the separate `ConsumerOutcome` observation. Each observation contains its bytes or terminal,
  `source_offset`, `consumer_read_ordinal`, and a `LocalStreamReaderId` made from the oplog index
  and binding slot of the record that introduced the reader.

All of these entries are hints (`is_hint()`): they take part in no `Start`/terminal pairing and
never satisfy a claim, so a stream-only change cannot desynchronize `Start`/`End` pairing.
`StreamRecordReference::{Local, Foreign}` makes the ownership boundary explicit. A received handle
is always persisted as `Foreign`, even if its producer fields happen to identify this oplog owner;
only a registration found in this owner's journal may become `Local`. Nested stream registrations
immediately preceding their enclosing item batch are validated and applied on a cloned index, so
the complete binding set and item become visible atomically or not at all.

Native external tools reuse these journals but deliberately expose a narrower shape. Their typed
input and structured success/custom-error result are fully materialized scalar schema values; they
cannot contain recursive typed streams. Internal envelopes lower the attachments to ordinary
schema values: `{ arguments, stdin: option<stream<u8>> }` and
`{ outcome, stdout: option<stream<u8>> }`. Recursive input materialization and reconstruction own
stdin; only the tool boundary converts its durable consumer to a WIT attachment. Prepared records
can contain Output mappings at normal result-leaf coordinates, so generic pumping delivers stdout
before stdin EOF or result readiness. `materialize_result` binds that existing output handle after
execution and draining join. The shared byte drain compares historical bytes and terminals without
writes or republication, independent of batching, and appends only the live suffix. Ordinary methods
still register outputs when returning. Requested output declarations participate in retry identity.

Who reads the stdin of an external call depends on the body. A component body reads the durable
input itself (`DurableToolStdinProducer`): each chunk and the terminal that its guest takes is one
guest observation, recorded at the consumption boundary, so a replay releases it at the same place
among the body's other recorded calls. The parent of the observation is the entity `Start`, unless
the read happens inside an open custom or batched scope. The records stay in the session of the
call and keep its attribution, because one session has one attribution
(`durable_stream/index.rs::apply_session_attribution`); the cursor reads the body from the
observation's parent, and `has_visible_scope_descendant` consults the cursor's decoded
`stream_observations` so that such a read counts as work of the body. A guest read asks for up to
`MAX_PACKED_U8_STREAM_ITEM_SIZE` bytes. The size is fixed and never configured: a replay that asked
for less would cut a recorded chunk in another place. In the replay of a completed body a read past
the recorded journal stays pending (`with_pending_reads_past_a_completed_record`), because a read
with no record delivered nothing before the body's `End`; the body gives it up again as it did in
the first run. In the replay of an incomplete body a read past the recorded journal takes live
input only after the natural replay tail and after the body claimed every call it recorded
(`InputObservationDelivery::incomplete_body`, `ReplayState::await_body_records_claimed`). The
cursor moves past a recorded `Start` that nothing claimed yet, such as the `now` that
`monotonic-clock::wait-for` reads after it resolves its own incomplete `Start`, so the tail alone
can come before such a call; a body that races its stdin against that wait would then take the
stdin branch that the first run did not take. A cancel by the client reads as one `cancelled`
item and then the end; a clean end gives no item. A reader that is dropped cancels nothing, also
when a failed attempt drops it, so a later attempt of the call finds the stdin as the client left
it; the end of the session cancels what nobody read. The cost: a dropped reader gives no backpressure, because its bus subscription is
gone, so every byte that the client still sends is journaled in the oplog until the call ends. A
reader that is kept and not read holds the client back as usual. A native body reads an in-memory
attachment that a host task fills, and its reads are host records.

The ownership layers are deliberately local. `DurableStreamStore` is the existing per-worker
journal/index store; it still owns queue admission, serialized local mutations, durable commit and
post-commit publication, and reports `StreamStoreError`. A per-invocation `StreamSession` runtime
owns binding-local mappings and consumes the store. Clones of one runtime share those existing
bindings, while separate constructors remain independent even when given the same session key;
there is no centralized session registry. Pure `SessionControlMetadata` lives in
`durable_host/durable_stream/session_state.rs`; its fields and nested `SessionTopologyMetadata`
are private. The projection owns mapping validation, topology completion checks, recovery selection,
and cancellation planning, including matching intents with their exact applied receipts. The store,
runtime and services query these operations rather than inspecting its maps; the runtime still
owns locks, routing and asynchronous effects. Intended cross-module streaming APIs use documented
`pub`, while implementation state and synchronization boundaries stay restricted.
`SessionValue` carries a schema value and domain mappings together, with
canonical result indices converted to binding-local transport IDs before it leaves the session.
RPC callers encode the mappings at transmission. Consumer endpoints own their read/replay state;
admission and local write contexts are explicit. These boundaries alter no wire or oplog format.

### RPC result versus stream draining

On the synchronous streaming path the caller calls `handle.complete(...)` with the result
*stripped of streams* (`strip_streams`) and only then returns the stream-bearing value to the
guest (`wasm_rpc/mod.rs`). The caller's RPC `End` can therefore already be recorded while items
are still being produced and consumed. Three crash windows follow:

1. Stream setup done, RPC result not yet recorded — replay finds an incomplete `Start` and
   re-dispatches with the same key; the target attaches to the same invocation.
2. RPC result recorded, streams partially consumed — replay returns the recorded result; the
   consumer session resumes by offset (below).
3. Invocation finished, session cleanup pending — `invocation_loop.rs::agent_invocation_finished`
   runs `complete_durable_streaming_session` after `on_agent_invocation_success`, appending
   protocol terminals and `StreamSession { Finished }` as hints after `AgentInvocationFinished`.
   Output materialization settles positional tail work before that boundary. Session completion
   runs inside the Store event loop, including after replay reaches live: unfinished host stream
   operations can hold producer/session locks across pending polls, so awaiting cleanup outside
   the event loop can deadlock and prevent the next queued invocation from starting.

Live and replay materialize declared streaming results inside `invoke_observed`, before clearing the principal, read-only mode and deadline or ending the primary's call-graph registration. Returning a stream handle is not parent completion: its producer can still admit and await tools. After production and positional tail work settle, prepare parent end, then settle children. Materialization failures use the existing invocation cleanup and failure selection. Session admission uses schema-level stream detection for inputs and outputs, including absent optional outputs. Result recording classifies only the declared output: input-only methods record a scalar terminal at the export's return and drain background readers before settlement. Snapshot calls pass no stream session.

Provider reconstruction drains terminal outputs against their committed records without waiting
for a consumer attachment; the consumer may already have finished and detached permanently.
For agent RPC, open outputs still require an active attachment before production.

For a native tool, body execution and stdout draining are joined before the structured result is
materialized. This ordering prevents a result from becoming durable while stdout is still
unvalidated. Historical stdout is never published a second time: every byte and the terminal must
match the producer journal before live output may continue.

Native tool output uses an owned attachment-to-bus relay. It publishes attachment failures as
Host-authored failed terminals, not Wasmtime transfer errors: dropping a native consumer after a
transfer error cannot carry that failure to the separate output bus. The relay and durable drain
run together under the tool task; teardown aborts the relay without manufacturing clean EOF.

Native output acceptance checks committed cancellation before taking a new scalar item or byte.
The durable drain installs the historical prefix allowance before activating the endpoint. A
Control terminal caps native acceptance at its recorded sequence even if the frontend runs ahead
of validation; a Source terminal must still be reproduced exactly. Cancellation does not unconsume
an already accepted in-flight write. A fresh write after the cancellation barrier takes nothing and
returns reader-dropped, while the producer invocation can continue.

### Replay of a caller's RPC inputs

A guest writes an RPC input between its other host calls, and a write ends only when the input takes
the item. The history after the call's `Start` can therefore hold completions, such as the timer
before the next item, that the guest consumes only after such a write. Unless the call has an `End`
with a recorded delivery marker, which replay reads ahead of the cursor, the wait for its recorded
result (`RpcCall::replay_deferred`) does not end before the cursor passes them. So a replaying call
binds its inputs before that wait (`invoke_and_await.rs::bind_recorded_input`):

- **Only a recorded binding is bound early.** Every root input must have its explicit mapping
  (`has_recorded_agent_input`). Before that no input took an item, so the call binds after the wait.
  For an ephemeral target, `RpcCall::recorded_fingerprint` reads the recorded preparation without
  claiming it. The dispatch and the replay of a recorded result open their own sessions, with the
  authority of that point. The drain of an input that was bound early keeps the session that bound
  it.
- **A replayed input opens where the recorded one did.** `wait_for_input_admission` waits until the
  cursor passes the first visible `AttachmentActivated` of the stream, or the terminal of a stream
  without items, if that comes first (`ReplayState::await_stream_opened`). A fork finds the activation that its source
  recorded through the position of the stream's registration, because the stream IDs differ.
- **A recorded item replays without an active attachment.** The item proves that the target attached.
  A fork, a revert or the deletion of the target removes the attachment, and a completed or dropped
  call has no dispatch that restores it. An item that the history lacks is still appended.
- **The drain ends with its source.** It is a producer task and outlives the Store. A drain that
  waits for the attachment stops when its source is aborted, so it cannot replace the registration
  of the rebuilt Store's drain.
- **A registration keeps its component revision** when an updated caller binds it again.

`StreamItems` records an item, but not when the guest's write of it ended. Replay can therefore end
a write earlier than the recorded run did. Known limits:

- A guest that makes other host calls while it streams can replay them in another order. The replay
  usually fails with a divergence. If the two swapped calls are of the same host function, each takes
  the other's ordinal and can get its result without an error, because a claim does not compare
  arguments.
- A crash after `AttachmentActivated` and before the writer's next recorded call has the same effect
  if another guest task makes host calls.
- A cut that keeps the completion of a later timer but not the first item stalls: no recorded item
  shows that the target attached, and the attachment is gone.
- A call that is dropped after the target returned, but before the caller recorded the `End`, leaves
  its inputs open live and withdraws them on replay. A crash after `Cancelled` and before the
  withdrawal's terminal can also refuse a write early. Both can make the replay diverge.
- A revert that leaves a call with a committed `AwaitedRpcRecord::Bound` and a local input open fails
  at the dispatch with "awaited RPC dispatch differs from its committed binding". A revert starts a
  new `producer_generation`, which is part of the input handles that the dispatch compares with the
  binding. A fork cannot reach this state, because a fork cut that leaves an awaited RPC incomplete
  is refused.

### Exactly-once item delivery

Delivery works by offsets, not by connection state. During reconstruction a consumer reads only
its owner's oplog: it resolves each `LocalStreamReaderId` to the binding table at
`introducing_oplog_index`/`binding_slot`, then replays journaled bytes and terminals in
`consumer_read_ordinal` order. It performs no source RPC, authorization, or attachment during
replay. Once live, it may fetch only the unread suffix after the last `source_offset`; the live
subscription samples the bus high-water under the publication lock and discards overlap by offset.
A restarted producer likewise rebuilds from its own oplog and resumes after its last committed
sequence.

`DurableInputEndpoint` owns the consumer reader, replay queue, packed-byte buffering and read
ordinal. Host projections journal and commit at take time; guest reads return a pending
observation for the native adapter to record at consumption. Completing a read restores its
source and advances the ordinal. Its `StreamSession` supplies binding-local
mapping and cancellation policy. `DurableInputProducer` is the Wasmtime adapter: it polls reads,
converts values and handles guest-drop cleanup. Read futures and cancellation futures have
different result types; cancellation does not manufacture a read result. Before any read, the
endpoint may instead be consumed as `ForwardedDurableInput`, preserving the original foreign
handle and avoiding attachment to the intermediary.

Native guest reads record one `ConsumerItemValue` or `ConsumerTerminal` at Wasmtime's per-read
consumption observer. The observer synchronously reserves the oplog position with `enqueue_add`,
then owned work commits the record under producer admission. Persisted metadata folds the record
from the oplog; the native continuation does not apply it again to a resident consumer head.
Before validating a host observation or source-loss overlay, capture `StreamTail` from the open oplog **before** loading the committed projection. Rebuild the affected head with `StreamTail::after`: discard overlap with the returned coverage and apply only uncovered facts through the captured horizon. A standalone store without covering metadata folds the missing committed range in batches. This includes native observations whose positions
are reserved but whose continuations have not entered the mutation lane. Re-observations retain
their original logical progress; prospective host records apply only after reconciliation.

Use `StreamSessionIndexService` for committed evidence. Consumer journal pages name visible positions per reader; `guest_last_ordinal` is inclusive so a partially consumed packed read still blocks disposal. `session_payloads` can resolve retained originals of re-observations even when a revert removed them from those pages. Use the indexed lifecycle proof for the initial pending invocation and producer coordinates for exact item reads. Extend the session fold when evidence is missing; do not add a probe or reader scan.

No history scan or additional metadata lookup is added to native reads. The record's position is the
guest boundary: replay retains the reconstructed item there until the observer acknowledges
waitable delivery or callback. After source/cursor readiness, `InputObservationDelivery::prepare`
waits for the consuming Store's `RuntimeStore::await_guest_blocked`: recorded async events reach
the guest only at a blocked wait, at most one event per block, live and replay alike. Native
reads share this gate with timers and accessor completions. A non-blocking poll or a yield
cannot consume an async input; a busy guest must ask through recorded synchronous host calls.
Host-side `consume_host` takes do not gate. Native guest write completions are not instrumented
by this gate. Those of RPC inputs are not recorded either; see "Replay of a caller's RPC inputs".
These records remain hints and satisfy no claim.

`ConsumerOutcome` reserves a separate guest boundary from the item stream's `ConsumerTerminal`. It identifies the same reader, terminal source offset and read ordinal, but advances no item progress and introduces no readers. The consumer head accepts one outcome observation only after the terminal observation. An outcome re-observation must reference an original `ConsumerOutcome`, not EOF; it preserves logical content while allowing a new guest owner after a cut. Consuming EOF does not acknowledge the outcome's replay boundary.

Native failed-terminal traps use the same preparation and blocked-wait gate. Wasmtime propagates
a producer error without calling its read-consumption observer, so the adapter acknowledges the
prepared observation immediately before emitting the native trap. Host take alone still records
nothing; the original terminal and diagnostic remain unchanged.
There is no extra durable call or delivery marker. Packed byte records contain only the bytes
the guest read consumed; later reads record the remainder. A crash between host take and guest
consumption leaves no consumer record, so restart re-reads the source by offset. Nested reader
identities resolve from the parent's assigned journal index before indexing or forwarding proceeds.
Store teardown abandons observation rather than recording guest cancellation. Zero-capacity
readiness reads consume no source item and record nothing. Host projections retain take-time
journaling and batching. Their records are skippable hints, distinguished from guest observations
by the consumer discriminant rather than the source binding.

Reaching a guest observation's physical position does not prove that the guest has reached
every earlier call: the cursor can retain unclaimed `Start`s. Before releasing a native guest
observation, replay checks retained Starts before it in the consuming invocation's root namespace.
Every such Start must be claimed, including host-internal descendants that share the import's
invocation id, or adopted as replay-inert by a cancelled parent's claim. Reserving an import's
ordinal is not enough: live host-internal calls run eagerly before the guest can observe the read.
The exception is an import that starts with `HostInternalCalls::ClaimedAfterResolution` (P3
`wait-for` and RPC to an ephemeral target) and is claimed but has no result at the read. It claims its
host-internal calls only after it resolves, and its terminal lies behind the read or was never
recorded, so waiting for those calls would block replay forever. The tool-result observer claims
its host-internal calls before it resolves, so they still hold the read.
The waiter releases the cursor transaction and advance gate while blocked. Existing retained
claims and ready host results remain accessible under a delivery barrier.

The consuming invocation's anchor selects the retained Starts that constrain its read; Starts
with another anchor do not block it. This prerequisite applies to guest input items and terminals, including tool
attachments and client-tool stdin. Host projections and `CompletionDelivered` keep their existing
ordering rules.

Guest observation writes coalesce their commits. The owned write calls
`DurableStreamStore::commit_through` with the reserved index and skips its own commit when the
owner's published horizon already covers that index. The horizon is the published
`last_known_status.oplog_idx` of a durable agent whose status is attached. Only the status task
publishes it, after a successful commit and the fold of that commit, and that commit flushed the
whole buffer through its sampled tip. A skipped write therefore returns a receipt that still means
durable and folded, and it writes nothing that could hide a fence: the next append or commit still
reports one. Ephemeral agents and a detached status have no horizon, because a weaker commit level
folds without storage and a detached status is not a fold. The read path also stays off the
`PrimaryOplog` actor, which runs commits inline. Only a re-observation reads the current oplog
index to bound its reference, and `upload_raw_payload` returns a payload at or below
`max_payload_size` inline without an actor request; a retired oplog still takes the actor path and
reports termination. Without these three rules each read waited behind the previous read's commit,
and each commit flushed about one entry. Tests:
`consumer_observation_commits_only_past_the_published_horizon` and
`blocked_durable_stream_batch_prepares_before_atomic_commit_and_append`.

Cancellation replay has an open limit: the adapter does not reconstruct the canonical
inline-versus-blocked cancellation return disposition. When cancellation cannot retain a
recorded guest delivery, it reports `UnexpectedOplogEntry` and poisons replay instead of
discarding the value. The runtime does not force always-blocked cancellation.

Producer identity is checked wherever a durable stream identity crosses a boundary:
`validate_forwarded_mapping` (`durable_session.rs`) requires the attachment's session key,
consumer and expected producer fingerprint to match the durable session, and producer-side record
application (`durable_stream/mod.rs`) rejects records naming another producer incarnation as
`CorruptHistory`. A recreated agent fails these checks and is never reattached to.

Randomness is allowed where it is recorded before it is observed: `caller_attempt_id` calls
`AttemptId::fresh()` only when no `CallerAttempt` record exists, appends and commits it, and every
later run reads the persisted value.

### Terminals

Tool schema-result mappings and output drainage have different lifetimes. `MaterializeResponse` retains Store tail activity only until mappings are published. Before mutation admission, `spawn_materialize_result` registers preparation and drainage in the context-owned schema output task group. Dropping the response observer does not cancel that work. Runtime teardown revokes the group, including work whose mappings committed before its admitted reply returned.

During guest execution and settlement, a Store task supervises native schema output failures. It propagates the original typed error, including `OplogFenced`, without waiting for guest completion. Stop that observer before joining the task group: its join set supports one waiter. Recheck its retained failure before cancellation arbitration, so cancellation cannot discard an already completed output failure.

Primary streaming results use the same early native ownership. Mapping preparation, guest producer settlement and outcome selection run with the Store scheduler active, before parent finalization, in live execution and replay. The invocation principal and read-only restrictions remain installed while guest producers run. Materialized output drainage remains after parent finalization. Native failure supervision stays active during finalization and stops before the output drain takes over the join set. A guest-declared error also waits for producer settlement before selecting the normal-return fallback; it is not a guest trap. Successful non-streaming calls settle their schema producers before releasing child calls. A deterministic guest trap or stack overflow selects the registered producers' trapped fallback before parent finalization and before `PrimaryStore` destroys the physical Store. The original context remains available for native output drainage and ordinary invocation failure bookkeeping. A pending lifecycle interrupt bypasses semantic selection; an interrupt during drainage revokes the work through ordinary teardown. Native output failures retain their typed errors. Invocation-owned drainage checks that each native output, including nested outputs, has a durable terminal before reporting completion. An aborted output without a terminal requests reconstruction; adapter shutdown alone cannot authorize successful session finalization. This check does not make Store-dependent projections independent of the Store.

After guest tasks and local tail work settle, the tool body selects outcomes for its registered schema producers and releases their active registrations. It joins materialized outputs, not unread local streams. Streaming result contracts and undeclared middleware error payloads start the cleanup deadline only after guest tasks exit. An allowlisted tool trap selects outcomes before physical Store destruction; the retained original context drains materialized output afterward. Store destruction closes projection dispatchers, but their adapter abort does not establish that a selected terminal became durable. Neither the success output-drain wait nor the retained-context drain currently has a cleanup timeout. Local cancellation revokes schema output work without selecting a semantic fallback.

`StreamTerminal` records one `Finished`, `Failed(StreamError)` or `ConsumerCancelled` terminal,
authored by `Guest`, `Host` or `Protocol`. The first terminal wins; a competing terminal cannot
replace it. Its independent `Source` or `Control` origin identifies whether the source produced
the terminal or an authoritative operation stopped the source. Reconstruction validates the
recorded item prefix in both cases, then requires a `Source` terminal to reproduce exactly or
stops at a `Control` terminal without waiting for another source event. A losing control request
cannot cancel reconstruction of a source-selected terminal. Fenced writes retain the complete
winning event, even after session completion; drains accept a Control stop only after validating
all retained items, including an open prefix without a terminal. Scalar source closure and malformed
values derive the same failure terminal live and during reconstruction: an exact recorded failure
replays, while a different failure or a failure before the retained prefix ends is divergence.
Author and outcome alone do not identify origin: both a natural host failure and administrative
cancellation can be Host Interrupted. A consumer drop records `ConsumerCancelled` and the writer's next write reports "reader dropped"; it does
not become a producer failure. Administrative session or slot deletion and expiry instead record
`Host / Failed(Interrupted)`. Traps, nonresumable source loss and limits retain their distinct
`Trapped`, `Interrupted` and `ResourceExhausted` failures. At invocation completion an open tool
writer becomes `Abandoned`; an agent writer still becomes `Finished` because its guest interface
does not distinguish close from drop. Session finalization closes unread inputs and open outputs
before appending its `Finished` record. A stream failing locally does not fail sibling streams or the invocation
(`tests/rpc.rs::stream_local_output_failure_does_not_fail_sibling_or_invocation`).

Competing invocation finalizers can encounter a retired or poisoned producer after another
finalizer committed the session's `Finished` record. The worker reads the locator from the persisted
control projection, independently of status publication, and checks the matching session record
without reopening the producer. A validated finish satisfies the
existing finalization obligation; it does not clear producer poisoning or authorize execution
again. Missing or invalid proof preserves the original failure. An observed shard fence always
propagates, even when the finish is committed.

An invocation failure drains its output pumps and input cancellations before sending
`Finished(Failure)`. A failed drain aborts the attachment with the original typed worker error;
it neither records a new session failure nor invents a stream terminal.

The session's `Finished` stores `Result<(), SessionFailure>`, separate from each stream's terminal. `Invocation` carries no text and is valid only when `lookup_invocation_result` returns `Complete(Err(..))`; resume and joined observers read that authoritative failure. `Interrupted(kind)` retains the interrupt kind, including entity cancellation for a cancelled tool body. `Protocol(text)` retains the message because no invocation record holds it. Start-side failure observers check the invocation lookup before choosing `Invocation`, since admission or startup can fail without an invocation failure record. The first session terminal wins across reconstruction.

`on_invocation_failure` commits the session terminal after the invocation's durable failure record and before publishing its completion. The loop and recovery pass session details only for invocations that use streams; the callback alone decides whether to finish, after ephemeral and monthly-limit trap conversions. A durable Suspend or Restart leaves the session open, including when it interrupts completion recovery. An ephemeral Suspend or Restart becomes an invocation failure; a user Interrupt retains its interrupt kind. A final Jump or ShardLost writes no session terminal. Retry teardown passes no session details. Completion events retain their existing errors, including the runtime error for an interrupt.

Drain-end completion and failure touch session state only for invocations that use streams. Failure checks for an absent or already-finished session before looking up the invocation result. The session index keeps exact lifecycle membership across chunks, independently of its bounded recent-status cache; stream-free results neither read session rows nor create control metadata.

The OTLP `session-result` event counts each callee `AgentInvocationReturned` and each caller `RemoteResult` journal summary. A scalar invocation terminal and a later `AgentInvocationFinished(Returned)` emit no such event.

The resident live bus carries `Item` or `Terminal { authored_by, terminal }`. It forwards the
same typed terminal through projections and output drains. Consumer terminal observations retain
the author as well as the outcome, so replaying a projection needs no producer lookup and keeps
the exact output terminal identity. `ClassifiedHostError` stays internal
to retry; both classifications publish `Host / Failed(Interrupted(message))`. A typed terminal
crosses a Wasmtime stream error without becoming a formatted trap. Agent readers accept only
`Finished` as clean EOF; every other terminal traps with its outcome in the diagnostic. Tool
stdin maps producer failures to the existing `byte-stream-failure` values instead. Raw tool
stdout preserves abandonment and resource exhaustion; legacy attachment cancellation becomes
`Interrupted`, not invocation `Cancelled`, because no invocation-cancellation record exists.
The attachment's sanitized failure message remains sanitized across this boundary.

The invocation session keeps the `golem.agent-invocation.v1` subprotocol and uses one
`stream-end` message in both directions. Its explicit stream direction distinguishes an input
producer terminal from an output consumer cancellation. The gRPC terminal retains its author;
the public adapter forwards the typed outcome unchanged, including a declared error's schema
and value. Unknown outcomes fail decoding rather than becoming clean EOF. Input producer
terminals use the ordinary sequential acknowledgement path; their exact retry identity includes
the outcome and author. A client may cancel an output consumer, but cannot choose that output's
producer outcome. Server-authored Control input terminals stop the client producer, including
consumer cancellation and finalization failures such as `Failed(Trapped)` or `Failed(Interrupted)`.
They keep their input direction and do not require a client acknowledgement. Source input
terminals stay on the acknowledgement path and are not echoed as Control terminals. The existing
sequence, epoch, cursor and cancellation-race checks apply; completion still requires every input
to be terminal.
A clean WebSocket close or a dropped connection only detaches the session. Neither records a
stream terminal nor cancels the invocation; local input EOF requires an explicit `stream-end`.

Until per-slot outcomes replace the legacy edge flags, Durable Streams sets `Stream-Cancelled`
only for `ConsumerCancelled`, `Failed(Cancelled)` and `Failed(Interrupted)`. Other terminals,
including `Failed(Trapped)`, report plain closure. This projection does not change the stored
terminal or its Source/Control reconstruction obligations.

Finalization uses the ordinary atomic vector batch: all terminal records precede `Finished`,
and commit precedes publication. Durable oplogs externalize records only above their configured
payload threshold; ephemeral oplogs keep the records inline in archive entries. The batch can
temporarily retain one error copy per open output stream plus serialized copies. Lifecycle
admission reserves for the maximum stream count, capped at the existing lane capacity; this
serializes oversized finalizations but does not impose a hard bound on their allocation.

### External HTTP input appends

`AppendToStreamSlot` resolves the route-authorized method and canonical input slot using the
invocation's pinned schema. HTTP POST validates JSON batches or packed bytes before dispatch;
it never retries a plain append transparently. `append_external_input_owned` checks the producer
epoch/sequence and commits `ExternalProducerState`, items and optional terminal in the same oplog
batch before publishing to the existing live bus. WebSocket input shares that history.

JSON batches emit one `StreamItems` record per value in a single atomic commit. The
`ExternalProducerId` identity distinguishes HTTP `Client(String)` from `Attached`, so a client
cannot claim the WebSocket's producer identity. Attached sequences count only WebSocket items
(including packed bytes), continuously across attachment epochs. The producer assigns global
sequences under its index guard and commits the transport-sequence-to-offset mapping alongside
the items. Nested coordinates use global sequences; retries resolve the original batch and retain
payload/topology validation. Resume reports the attached counter, not the global stream count.
After another producer closes the input, fresh attached frames already in flight are discarded
without failing the invocation. Items after the attached producer's own End remain protocol errors;
terminal authorship is reconstructed from the producer head and stream terminal offsets.

An open-stream duplicate returns its original offset and the producer's highest accepted sequence,
not the current stream tail. After closure, only the original closing tuple is a producer duplicate:
the persisted producer head must match the terminal offset. Other tuples return Closed; an ordinary
producer-less empty close remains idempotent. No resident dedupe state or new replay path is used.

### Mutation ownership

The committed status fold borrows the decoded stream-session record retained by a live append, whether its payload is `Inline`, `SerializedInline` or cached `External`. Cancellation intents and exact applied receipts fold in order, and initial `Attached` evidence joins the pending request retained by the forward history fold under the same bounds and identity checks as reconstruction. The live fold does not normalize or download stream-session payloads. Receipts with missing decoded records use bounded reconstruction that reuses the supplied entries and hydrates only missing session records. Cached records stay decoded even in a mixed receipt, and deleted records require no payloads.

Each resident `DurableStreamStore` retains one local mutation task and request channel; this is the
existing store, not a new actor or wrapper. `StreamWriteAdmission` reserves count and bytes for a
detached operation across local writes and remote waits. The same task polls these operations
independently of the serial local writer. Operations acquire the session lock before calling
`admission.submit`; queued bodies never acquire that lock or wait for peer attachment RPCs.
Finish keeps the lock through topology validation and the durable session terminal.
Guest nested-output drains recover journaled mappings while holding this lock before allocating
transport IDs. Independent session runtimes share the lock, but not their mapping tables or ID
counters; locking alone cannot make a stale allocator see mappings committed by another runtime.

Each submit receives a `StreamWriteContext` and returns after the durability receipt. The admitted
operation joins status callbacks after releasing its session lock and before returning to its
caller. A peer RPC that depends on folded status follows `commit_consumer_journal`, which waits
for that fold on the serial status actor. Neither status folds nor live delivery block the next
same-session write. Nested same-store writes pass their context and run inline with
independent unfinished-effect tracking: a successful sibling cannot hide another write's failure.
Contexts cannot cross stores or outlive their write. Operations reuse admission for subsequent
submits rather than acquiring another reservation. Neither producer-index guards nor session
control-metadata guards may remain held across a submit or a remote call.

Live publication receipts accumulate on the admission and are awaited only after the operation
returns and releases its session lock. Normal publication retains admission until delivery;
lifecycle admission is released before the caller waits for terminal delivery, so stalled readers
cannot exhaust cancellation capacity. Dropping a caller does not cancel admitted work.
Durable activity covers each local write through its status callback, not the remote waits
between writes. Retirement can therefore interrupt an operation between submits: peer waits are
cancelled and the next submit fails closed; already committed records drive recovery. Metadata
reads and spawned storage retain their own activity tracking. Retirement closes admission and
rejects queued writes while active local work drains.

### External cancellation and deleted URLs

HTTP export controls reuse `ControlDurableStreamAttachment`, with a system-only export request
carrying the route-authorized method and optional canonical slot. They do not interrupt the worker.
Before preparation, session DELETE also withdraws the invocation if it is still pending.

Session DELETE commits `CancelRequested` and cancellation intents for open stream mappings.
It retains readable history and leaves existing terminal outcomes unchanged. Pending output
streams immediately read as cancelled; later result materialization commits their cancellation
in the same batch as registration and the result, without starting new drains. Replay still
reconstructs historical drains and journaled observations. Cancellation is cooperative: code
independent of the streams can continue changing state, doing I/O, and returning a result.

Unprepared slot reads return an empty closed, cancelled slot when session cancellation or expiry
is recorded, or invocation lookup reports `InvocationCancelled`. The session status and invocation
result are separate reads: cancellation can precede withdrawal or commit between those reads.
Other invocation errors still fail the read. Empty long-poll reads return 204, including before
preparation and after reconstruction; ordinary GET returns an empty page and HEAD reports closure.

Slot DELETE resolves the canonical schema slot under the session lock shared with result
materialization, then atomically commits its cancellation intent and `Tombstoned` record. The
tombstone records input/output role so a same-named input does not cancel a later output. The
URL subsequently returns 410 for GET/HEAD/POST/DELETE and 409 for PUT. Oplog history is retained;
recreating a stream requires a new session. Session inspection still lists deleted slots.
A slot control names the invocation and the slot direction of the caller's access decision, both
from the executor's own read. When either differs, it changes nothing and answers not found; a slot
control without one of them is refused. A session control names neither.

`ConsumerCancelApplied` acknowledges the exact persisted intent after local producer commit or
an acknowledged remote cancellation. Each intent also records the consumer's owner-local
invocation key, so routing and authorization can be reconstructed after a fork clears live
attachments. It is not a guest `ConsumerTerminal`. A crash between
producer commit and this receipt retries cancellation idempotently. Pending intents are folded
into `AgentStatusRecord` and keep even idle workers in assignment recovery, including caller-side
sessions without local `Prepared`. Applied intents no longer keep the recovery catalogue alive;
the original intent remains available for authorization and replay. Remote retry and receipt
writing share one lifecycle admission, with the remote call outside the local writer and without
holding the session lock. A peer result observed after local retirement is discarded; recovery
retries from the committed intent.

When changing stream shutdown, keep the write body and its commit callbacks under the oplog generation's `WorkerTasks` until the status folds finish. A transport may disconnect after `Finished`, and a cold resume has no invocation loop to drain the detach. Seal stream-write admission and drain it before closing metadata or stopping the actors. Do not wait for network delivery under this admission.

### Consuming and appending to external Durable Streams

`durable_host/external_durable_stream/mod.rs` implements `durable-stream-reader` and
`durable-stream-writer` resources in `golem:agent/durable-streams@2.0.0`. Their serialized,
non-cancellable `ReadLocal` constructors authorize before selecting Current+Live authentication. The internal revision read may include plaintext, which selection discards. Constructors record immutable options and a stable secret identity with the selected revision or typed refusal, never plaintext. A refusal remains authenticated-but-refused, not anonymous. Infrastructure errors propagate without a fabricated selection. Completed constructor replay validates the guest descriptor and restores the recorded auth without another lookup. Resource identity is a role-separated hash of options, secret identity and selection outcome, including config key and category but excluding diagnostic `resolved_at`. Drop only deletes the table entry.

Recovery snapshot loads recreate resources with deferred auth, without owner or revision lookups. `is_recovery_snapshot_load` includes both non-live recovery and the explicit recovery-load marker when the cursor is already live. Read/append during that load return typed `InvalidRequest` with no effect. Completed operation replay returns its recorded result without authorization, secret lookup or HTTP. Incomplete repair validates stable identity, options, operation inputs and substitutions against the recorded auth, then uses its recorded revision. Each new live read/append independently authorizes and selects Current before Start, including on a retained or snapshot-restored resource. Neither replay nor a concurrent operation changes the constructor's selection. A constructor refusal does not prevent a later new operation from selecting again. Manual-update snapshot loads still authorize/select at construction, and their reads run live; append remains forbidden by the load's read-only guard. The suppressed-and-not-live authorization bypass never bypasses secret destinations.

The finite async `reader.read` (`ReadRemote`) and `writer.append` (`WriteRemote`) methods use
cancellable `DurableCallSession`s with exact request-payload identity. Their requests contain the resource ID, immutable options, operation-local auth and operation-specific fields. A successful auth selection records one Authorization-header substitution with secret identity, path and revision, never material; anonymous and refused selections record none. Replay derives the expected substitution from recorded auth and rejects inconsistent metadata. The resource ID hashes the operation's options and auth, so rotation can give successive operations on one resource different IDs. The operation-local descriptor makes repair independent of a native handle or constructor skipped by snapshot recovery.
Resources hold no cursor or producer progress. There is no new session journal, background
ingestion task, or top-level oplog entry. External reads are positional host inputs; forwarding
their values into native agent streams uses the ordinary stream machinery above.

`services/external_durable_stream/` owns the injected HTTP client and protocol codec. The
`ExternalDurableStreamService` is propagated through `All` and `HasExternalDurableStreamService`
to the worker context, including fork, direct RPC and debug construction. The host retains
durability, authorization, secret resolution, quotas, memory admission and interruption handling.

Read `End` records the complete payload together with the peer's opaque offset and transport
cursor. HTTP reads consume a complete bounded body; SSE closes after its first complete
data/control pair or control-only checkpoint. Partial bodies and SSE data without control do not
advance the checkpoint. The SDK retains the pending batch and item/byte index and fetches again
only after draining it. `now` is resolved once by catch-up. Up-to-date and empty results are not
EOF; only the closed flag ends a stream, after delivering the final payload. HTTP 410 is an error.
HTTP `Stream-Closed` is set only by case-insensitive `true`; other textual values, including
empty, are unset. Duplicate, non-textual and oversized headers remain protocol errors.
`Stream-Up-To-Date` retains its separate strict flag parser. Golem gateway stream and session
metadata responses emit `Stream-Closed: true` when applicable and otherwise omit it; session
manifest `closed` fields remain JSON booleans. Successful SSE reads use JSON control flags,
not the HTTP flag parser.

Append `Start` records the resource ID, exact sequence, payload and close flag; the writer
descriptor supplies the producer ID and epoch. JSON values
are individually encoded and framed by the host, preserving nested arrays and integer lexemes.
The SDK assigns an immutable pending request before awaiting, advances the sequence only after
acknowledgment, and retains uncertain requests across cancellation. Completed replay performs no
HTTP. Incomplete writes repair with the same tuple under the existing `Start`.
An acknowledgment ahead of the submitted sequence is a producer-diverged error for these
non-pipelined writers, not permission to renumber data.

Both methods resolve replay before current authorization, secret lookup or network I/O. Constructors retain the borrowed secret's stable identity and their own selection independently of the secret handle's lifetime. Both initial selection and every physical send use `EgressHolder::resolve` with `HostClient`: Hold and network authority, plus the selected revision's destinations, replace Reveal and entity revealable-key checks. Tool/entity egress fails closed before secret lookup. A send uses the operation's fixed revision through Live resolution, using the cache only for an exact revision match; it never uses Historical material. Rotation does not change a repair's credential. Rotation and deletion become visible through cache invalidation or refresh, not necessarily at registry acknowledgement; once deletion is visible, the resend is refused. The resolver validates stored material against its stored schema; the stream requires a string and sends it as Bearer without exposing it to the SDK. Canonical egress refusals and unsupported network targets return non-retryable `PermissionDenied` stream errors; infrastructure failures trap. One absolute deadline covers Current selection, send admission and HTTP. A selection timeout is recorded as a typed result, and incomplete repair gets a new budget without changing its recorded inputs. The authorization permit stays alive through the send. HTTP
is restricted to literal loopback IPs and case-insensitive `localhost` names or dot-delimited
subdomains, with at most one terminal DNS dot. A reusable local HTTP client bypasses proxies and
resolves localhost names to IPv4/IPv6 loopback candidates without rewriting the URL authority.
Literal loopback destinations remain unchanged. HTTPS uses the normal client's DNS and proxy
behavior. Redirects and automatic HTTP retries are disabled. Remote errors are typed durable
results. SDK retry budgets/backoff use durable clocks and waits, outside custom durability wrappers.

`durable_stream.external_batch_max_size` bounds payloads and accepts human-readable SI/IEC sizes
(default `8 MiB`). Codec buffer reservation uses existing memory admission and is held through
durable completion: ordinary batches reserve `6 * max_size + 2 MiB`, SSE reserves
`32 * max_size + 2 MiB`. The codec documents retained buffers, allocation growth and raw-JSON
nesting-stack accounting beside its limits. This is not a bound on imported DTOs or the HTTP/TLS
implementation's buffers. Existing HTTP quotas apply. A long-poll remains resident
until its bounded attempt finishes; durable SDK sleeps between attempts can unload normally.

Fork/revert uses ordinary retained-prefix replay: a cut before read `End` repeats the read, an
`End` without delivery waits for replay tail, and a delivered batch rebuilds its remaining guest
buffer. Golem forks retain external URLs, checkpoints and producer tuples. They never create a
DS-level fork or allocate a new producer identity/epoch. Deduplication depends on peer retention;
divergent forks sharing a tuple are not independent external writers.

### Tests

`tests/rpc.rs::{durable_streaming_output_recovers_after_executor_restart,
durable_streaming_input_recovers_after_executor_restart,
caller_recovery_restarts_input_drain_after_rpc_result_commit,
callee_recovery_continues_output_after_committed_item,
malformed_request_after_streaming_result_terminalizes_open_streams}`. These mostly assert the
recovered *values*; offset- and terminal-shape assertions are proposed additions (see
`testing-patterns.md`), not existing coverage.

`tests/rpc/timed_input.rs` covers a caller that waits for a timer before each input item: suspension
and crashes around the mapping, the attachment, the items, the result and the drop of the call, with
durable and ephemeral targets, forks, reverts, updates and a deleted target. Most tests check that the
caller records each item once. Those whose durable target reads the whole `u32` input alone also check
that it read each item once.
