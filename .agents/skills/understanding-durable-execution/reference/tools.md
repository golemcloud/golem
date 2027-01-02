# Tool invocations and entity bodies

Detailed mechanics behind the "Tool invocations and entity bodies" section of `SKILL.md`. Paths
are relative to `golem-worker-executor/src/` unless stated.

`durable_host/tool/mod.rs` implements `golem:tool/host@0.1.0`. Every live tool admission is
authorized, ambient or underlying; middleware descendants also retain the original calling
principal, but the principal is identity, not authority.

### Non-stream tool return stops Store driving

Commands without a stream type in their result or declared errors use `worker/invocation.rs::run_tool_guest_call`. Middleware uses this cutoff only with a presented definition whose output contract has no stream type. The existing `run_concurrent` driver returns when the host observes the export result, and the executor never drives that Store again. This is not an instruction-exact fence at canonical `task.return`: the unchanged runtime may run a same-dispatch suffix before the host observes the result. SDK function return and guest task exit are also distinct boundaries. Agents retain their existing tail semantics.

Commands with stream-typed outputs and middleware without a presented definition retain `SettlementDeadline::GuestTasksExited`, schema-output supervision, and the Store-driven output drain. Producing returned streams is command work, not background work. Their existing settlement is not replaced by the non-stream cutoff.

Finish accepted host obligations without resuming the guest. Frontend publications retain their accepted items and receipts in host-owned tasks outside the Store driver. Each frontend orders its return terminal after its own accepted publications; an unused backpressured frontend must not withhold a recorded sibling's End. Projection admission closes with frontend retirement, even if resources retain sender clones. No new Wasmtime API or bridge opt-in is used.

Host-owned call initiation uses `concurrent/initiation.rs` context windows with owned inputs and outputs. The common authority, replay and Start algorithms run in worker metadata jobs; only short synchronous windows access the original context. Each queued window retains the originating invocation and guest-task context through `CapturedAttribution`. The root driver services those windows alongside the export future, not as a separate runtime activity that would veto suspension while idle. After raw return, a native drain services the same queue without polling the Store. Initiation registration lasts through the final session handoff, not until the guest consumes the session. Inline paths execute the same windows immediately. Cutoff-enabled guest imports use this ownership path for Ready requests, the promise, WebSocket and HTTP request builders, and replay-only claims. Agents, streaming tools and host-internal initiation retain their existing ownership paths. Strict recorded-Start matching and replay-to-live admission remain unchanged; finishing initiation does not dispatch the host effect.

Successful return seals initiation admission and joins accepted initiations. Terminal disposal instead closes the queue and cancels outer protocol waits, including waits outside a context window. A runner-owned guard closes on future destruction; physical Store disposal and context destruction also close the service. Entity cancellation retains its semantic disposal marker and interruption classification. Inner append jobs are not cancelled: their receipts and accepted-call guards retain cleanup ownership through an abandoned final window. Retained-context cleanup joins outer initiations before draining those receipts and disposal events, so a worker retirement cannot wait forever for an unserviced window.

`ToolFrontendScope` belongs only to the non-stream cutoff path and keeps recording tokens separate from body-private frontends. Accepted child inputs capture recording ownership before their independent execution task starts and stage input before body-admission gates. Tool stdin pumps finish copied items after cutoff closes queue admission; table-held, untransferred stdin switches from Pending to bounded Completion mode so an absent reader cannot prevent settlement. Accepted recording settles before frontend retirement. Retirement releases unused frontends and blocked publishers; unexpected source closure remains an error.

Return preparation abandons still-open tool writers through their normal durable terminal path and preserves explicit terminals. The raw-return latch survives subsequent host materialization errors: the runner destroys the Store structurally and retains its original context for host-only cleanup instead of retaining a runnable Store. During completed reconstruction on the non-stream cutoff path, an incomplete guest import parks before repair authorization or live admission; this includes writer imports. Host-internal accepted attachment reconstruction and required cleanup still validate their recorded terminals. Only monotonic-clock `wait-for` permits its incomplete internal deadline-read subtree to remain inert during completed reconstruction. Streaming commands, agents and incomplete entity reconstruction retain ordinary repair. A crash before the entity terminal re-executes the body under the existing replay contract and reaches a new host-observed return; no durable return marker is added. Never weaken strict matching or retain all Store futures to repair an ownership gap.

Completed body reconstruction does not accept a new cancellation outcome. A repeated structural cancellation still closes stdin that has no durable attachment identity: that closure is an unrecorded input the guest may need before it reaches a recorded finish call. A repeated drop of the nested import closes nothing, because the live drop only requested cancellation; the body receives the recorded request at its delivery marker. Of the ways the nested import can end, only a guest drop requests cancellation: a host failure while the import waits for the result records no request, so recovery runs the body again without one. Durable stdin and output attachments retain their recorded terminals, and the selected operation outcome remains unchanged.

### Cooperative command cancellation

Caller `cancel()` records `GolemToolCancel` and requests cancellation of the command; it does not abort the body or select its terminal. The cancellation scope is `InvocationCancelScope { invocation_id, entity_parent_start_index }`. The entity Start distinguishes commands whose invocation ID is inherited from the same enclosing invocation. `invocation-id()` keeps returning that inherited ID. External invocation cancellation also requests its active command scopes. The worker state actor commits and validates each still-open entity request before publishing it to the registry; a request racing a committed body terminal cannot change the result.

Commands observe the request through the same durable invocation-context imports as agents. Returning `tool-error.cancelled` is valid only with a committed request for that exact scope; an unrequested cancellation becomes a remote internal error naming the missing request. A command may instead finish successfully. Structural teardown still disposes the body, independently of cooperative cancellation.

Native commands receive an observation-only `NativeToolCancellation`. Its reads use durable calls, including replay delivery and discard boundaries. `NativeCancellationScope` owns the original context and every pending observation operation. Closing the body synchronously drops those operations and the retained context, even if a native handler retains an observation future without polling or dropping it again. Escaped handles cannot open new calls after body closure.

### Authorization of every admission

`prepare_tool_call` builds one Tool permission target for both `ToolCallTarget` variants. The
owner path is `caller_tool_owner` over the owner component metadata and `ToolCallTarget::tool_name`,
which for `Underlying` is the terminal tool of the pinned plan. The owner path therefore names the
calling component and the logical tool, never the middleware or implementation component. This
departs from the Agent Permissions specification, which names the declaring component. The resource
is the command path and canonical arguments that the selected layer receives, after
`boundary::prepare_underlying_tool_call` has projected the request and `describe_tool_command` has
validated it.

An `Underlying` capability only makes the next plan layer reachable. Reachability and permission
are both required: permission for the outer command does not automatically authorize a different
inner command or different arguments. Both actual representations must be permitted, so an adapter
that rewrites a request may need grants for both.
There is no inverse projection from inner to outer permissions.

- Replay claims in `dispatch_tool_attempt` precede `prepare_tool_call`. A recorded acceptance or
  rejection replays without consulting current authority; an incomplete accepted call is repaired
  under its original `Start`; only an admission at the live tail is checked.
- Authorization can await the synchronized authority boundary. The capability is checked again
  where the child operation is registered, so a use that loses the race with handler return is
  rejected with `Denied`, never admitted after revocation.
- Every nested guest admission entry point (`underlying-tool.invoke` and
  `tool-rpc.invoke-and-await`) holds a `TailActivity`
  (`tool_admission_activity`) until the rejection is recorded or the execution is spawned.
  This is defensive ordering for raw-ABI or custom-scheduler guests, not a demonstrated
  normal-EXIT path through the supported SDKs: their runtimes retain pending imports or cancel
  them before exiting. The pinned Wasmtime runtime can fail when completing an import after its
  caller thread has exited, so this guard does not promise support for that raw-ABI case.
  `invoke-and-await` drops the activity before awaiting the result, which may wait for the
  parent's end.

### Authority in entity Stores

Invariant: tool and middleware code acts as if it were inlined in the owner agent. An entity Store
has no authority of its own; it authorizes with the owner's wallet and the invocation scope of the
Store that started its invocation, under the same rules as the primary Store. The scope is resident state: `EntityInvocationDurability::from_started_request`
captures `current_invocation_scope_card` from the calling Store (the primary's admitted scope or an
entity's inherited one) into `EntityInvocationScope`, live and on replay, because the calling Store
has reinstalled its own scope from recorded data by then. Nothing about the scope is added to the
entity `Start`.

- `set_entity_invocation_scope` installs the card as `inherited_invocation_scope`, separate from
  `invocation_scope_card`, so `self_wallet` never hands the caller's scope to middleware code.
- `set_entity_invocation_scope` also installs the call's `EntityCallIdentity`: the tool call's
  caller and, for a middleware layer, the wrapped tool from the pinned plan.
  `instantiate_entity_with_scope` installs both before the component starts, so start-up code
  (the core module's `_initialize`, which runs Rust constructors) can read the installed caller.
  Every import that calls another agent is async and start-up code runs in the synchronous
  `_initialize`, so start-up code cannot call out; the middleware body calls out as the wrapped
  tool. Removing the scope removes both. The code of an open entity invocation
  that has no caller gets `MissingCaller::into_host_error`, a permanent host error: the invocation
  fails once and never acts as the agent.
- The inherited scope applies as soon as it is installed. The entity's first live authority
  boundary checks its roots with the card service; an unknown root is an error, as in the primary
  Store after replay. A revoked or expired root removes the inherited scope, as it removes the
  primary's scope, and descendants started later inherit no scope.
- `rederive_agent_effective_surface_from_wallet` re-derives entity surfaces too. Card events are
  consumed by whichever Store reaches the serialized boundary first, but all live Stores read
  one immutable `OwnerWallet` snapshot belonging to their `OwnerExecution` replay generation.
  Membership, wallet generation and component metadata are published together. Stores own scopes
  and cached effective/delegation surfaces, not independent live membership maps. At each live
  boundary, `synchronize_owner_authority` also excludes pending/recorded revocations and removes
  a scope with a revoked root. A sibling's install or concrete source transfer therefore changes
  the next authorization in an existing Store without requiring the producer to return.
- Removing a scope also removes its upper restrictions, so the Store continues with its wallet
  authority. This is the primary Store's policy, which entity Stores follow.
- Card interest is the union of canonical wallet IDs, independent scope roots and admission
  candidates. RAII contributions release only their own interest. Entity finalization owns the
  scope contribution before Store construction; the Store retains it through repair and retained
  settlement. Result observer loss or sibling refresh cannot erase another contribution. Generation
  matching and serialized activation/cache removal prevent old cleanup from removing replacement
  interest. Accepted wallet work retains candidate interest until canonical publication takes over.

### Env overlay

An external tool start (`invoke-tool`, the session protocol's `toolStart`, hosted or not) may carry
an env overlay: names and values that its starter supplies, such as the CLI's `TERM`, `COLUMNS`
and `LINES`. The executor knows nothing about what they mean.

- `AgentInvocation::ExternalTool` records it in `PendingAgentInvocation`, and it is part of the
  caller request (`same_caller_request`): the same key with another overlay is a key conflict.
  The resume of a session never carries it.
- `EntityInvocationRequest.env_overlay` records it with the entity `Start`, like
  `authority_wallet`. `from_started_request` copies it into `EntityInvocationScope` live and on
  replay, so a body that finishes live after a restart sees the original values; the overlay is
  never re-read from the restarted request.
- A tool call made from an entity Store copies that Store's scope overlay into its callee's
  request (`dispatch_tool_attempt`), so it reaches every depth, middleware included. The native
  external-tool task passes the accepted invocation's overlay. A call from the primary Store
  carries none: the primary Store is shared by all invocations of the owner and keeps no
  per-invocation overlay.
- `build_filtered_environment` applies the scope's overlay after the `env:read` filter of the
  owner's env and the Golem variables (`AgentConfig::apply_env_overlay`). The overlay is the
  starter's data, so it is not filtered; it never replaces `GOLEM_*`, `TMPDIR`, `TOOL_TMP` or
  `TOOL_CONFIG`. The guest's `get-environment` records the admitted view, so completed replay
  returns the recorded values.

### Private directories

- A tool activation (`EntityActivationPolicy::Tool`) gets a `ToolView` of the sandbox in
  `create_entity_context`; middleware and the agent do not. The view shows the invocation's own
  `/tmp/<tool>`, `/etc/<tool>` and `/mnt/<tool>` in place of the agent's files there
  (`filesystem/sandbox/host_adapter/tool_view/`). The agent's files are in `<sandbox>/agent` and the
  private directories in `<sandbox>/invocations/<serial>`, so snapshots and inspections never see
  them, and both count against the sandbox quota.
- Only an ordered file effect creates the private directories. A stat has no place in the order and
  a completed replay does not run it, so it creates nothing.
- A path that names scratch needs no permission. `agent_path_target` marks it confined: the walk
  fails when the path leads anywhere else. Use this helper for each path target of a descriptor.
- Changes in scratch do not change the `TreeMark` of the agent's tree.
- `discard_private_directories` in `durable_host/tool/accepted.rs` removes the directories after the
  terminal of the body is stored and its Store is gone, before the caller has the result. The removal
  frees quota that overlapping bodies can use, so it is an ordered effect with one
  `FilesystemOrderingPoint` anchored at the entity `Start`, point 0. It writes the point only when
  the body ran an ordered file effect, or when a cancelled body was still replaying incomplete. A
  `Skipped` terminal writes none, because replay runs no body.
- That ordering point follows the terminal. A completed reconstruction therefore keeps a
  `HistoricalReconstruction` hold until the removal ends, and the cursor lets a held entity consume
  a point that is anchored at its own `Start`.
- A failed removal keeps the terminal and invalidates the filesystem generation while the removal
  holds the order. The directories that stay on disk count against the quota, and a replay does not
  have them, so no later effect may run there: `effect_order` also refuses an effect that was
  admitted before. A file call that the invalid filesystem refuses, in a tool body or in the agent
  itself, fails with `RecoveryRequired`: it records no result, and the retry policy does not count
  it. A durable agent then replays on a new filesystem, an idle one at once. An ephemeral agent
  cannot be reconstructed, so it ends.
- A crash between the terminal and the point leaves no point; the removal then runs live at the
  replay tail. An owner failure or an interruption removes nothing: the whole sandbox goes.

### Wallet publication and historical reconstruction

Live wallet writes prepare from the serialized predecessor under the card-event boundary and
validate generation admission **before append**. The existing status actor owns accepted
`WalletCommit` work, its append token, candidate contribution and guard through commit/fold,
snapshot publication and authority invalidation. Cancellation before acceptance publishes nothing;
cancellation after acceptance cannot abandon publication. The actor never waits for a Store to
resume. Source transfer releases the source boundary before target delivery and resynchronizes
afterward. Save-hook live transfer/revoke uses the same transaction path.

Generation replacement seals old append admission and drains accepted work without holding the
card boundary or the Worker instance lock. Under the boundary it then settles buffered work,
selects one committed horizon, and builds the wallet and replay state from the same baseline and
horizon before installing them with a fresh matching append handle. The wallet starts from the
component or selected snapshot. The existing replay cursor reserves an owner projection only when
it commits a wallet event, never on speculative reads. There is no auxiliary wallet-history scan
or wallet cache in agent status. Each event carries its physical-prefix receipt through ordinary
delivery, including deferral to retained Starts. Revision metadata preparation runs independently
of delivery; Root installs initial files and metadata when it receives the update. Stale handles
cannot publish into the replacement generation.

Physical projections and Store-local preparations use `WalletCards`, a persistent ordered map of
shared immutable card payloads. Cloning a retained prefix shares the tree; a membership edit copies
only its search path, not the other cards. Unchanged-membership audits share the same tree. Pins
validate all recorded IDs before removing excluded membership; they do not rebuild the retained
subset. For N distinct installations with every prefix retained, card payload storage is O(N) and
membership-node storage is O(N log N), rather than a full wallet per event. This bounds wallet-copy
amplification, not total replay memory: retained events, pin ID lists and independent entity
baselines still occupy their own storage. Receipts remain distinct physical-prefix evidence and
retire at the existing delivery, invocation and entity-settlement boundaries.

Config reads classify a key as local or secret only after durable-call resolution, including an
incomplete call's live continuation. Classification captured before preparation can miss a new
secret-hold requirement when an update changes the key's source.

Failed retained preparation enters the existing owner-failure election before retiring the wallet
generation. It releases its typed error receipt before election or entity drainage: an in-progress
terminal selection can need that receipt before election can proceed. The elected cleanup
interrupts the primary and fences the matching entity execution;
it does not enqueue a generic restart. An elected `RecoveryRequired` remains an infrastructure
recovery failure even if retirement makes the observing host call return `Jump`. An earlier
trap or lifecycle winner keeps priority, and ephemeral agents retain their fail-stop behavior.

Historical Stores retain their recorded admission wallet and ordered replay preparation, not the
latest canonical snapshot. Each outstanding entity retains a wallet-prefix receipt captured at
its first committed body entry or Start, before trailing hints. Before that boundary exists, its
claim-time prefix allows pre-Start body work to run without waiting for itself. Delivered events
advance the local generation; later physical read-ahead cannot change the retained seed. Store
construction uses this evidence, not the cursor's latest prefix. Guest wallet reads are recorded
separately, as described below.
Primary pins resolve definitions at their own physical index, even when a sibling consumed the
install. Retained Starts preserve pending preparation; cancellation lets the next boundary help
finish it. Completed bodies remain historical through validation; incomplete bodies adopt canonical
authority only at their own live transition. Root-only effects do not mutate an entity's historical
view. Ordinary event delivery changes local membership, not the complete physical projection:
another Store can have advanced that projection past events still deferred to an unclaimed Start.
Runtime-derived-card audits retain their physical-prefix evidence independently of the delivered
event queue. Lookup drives ordinary replay and consumes that evidence without reading history
again. Evidence ends with its primary invocation or entity reconstruction lifetime. For example,
Start 11, install 12/gen 1, End 13, audit 14/gen 1 must validate against generation 1, not Start 11's
generation. A missing post-End audit is repaired only after ordinary replay exhaustion and the
call's normal live continuation; unrelated committed hints do not prevent that repair.

Live authority publication waits for the physically consumed prefix and its final projection,
outside the card boundary, then rechecks under the reservation lock. It publishes reconstruction
once; subsequent live commits cannot be overwritten by historical projection. Target growth after
publication retires the generation for ordinary reconstruction rather than folding old history
over live state. Live revocation and expiry checks remain part of authority synchronization.

Card events are hints positioned after the entry that precedes them, so replay can apply an event
before a guest read that observed the wallet without it. Guest wallet reads are therefore recorded
(`permissions/wallet.rs`): `self-wallet` is a `ReadLocal` call whose `End` (`PermissionWallet`)
holds every listed `StoredCard` and the lent `ScopeCard` when it was listed, and `self-version`
records its `PermissionWalletVersion` token. Replay of a completed read returns the recorded view
and reads neither the wallet nor the card registry. A read whose `Start` has no committed `End`
was never observed by the guest; repair completes it live at its own `Start`, after the live
transition, against the canonical live wallet. A crash after a committed `End` replays the
recorded view. The authorization decisions of `inspect-card`, `derive`, `derive-from-wallet`,
`derive-scope` and `install-card` are recorded in the same way, in `ReadLocal` decision calls
that hold the outcome and the wallet data it used (see "Card authorization decisions" in
`SKILL.md`). Do not substitute current live state for recorded inputs or weaken replay checks.
Tests: the `wallet_reads_survive_reconstruction` and `card_decisions_survive_reconstruction` cases
in `tests/scope_cards.rs`.

### Structural tool authorization

`authorization/targets.rs::tool_target` constructs a canonical request from the effective tool
definition and typed arguments. The permission owner stays in the calling component's namespace.
Command aliases normalize for authorization only: the persisted `ToolInvocationDescriptor` keeps
the original command path for replay claims. Argument strings are literal values; stream-bearing
values are `Opaque`, never a policy wildcard, and authorization does not read them. Repeated
options and count flags retain occurrences; the CLI tail separator is not a positional value.

The common card algebra matches exact complete commands, unordered additive flag requirements,
and an ordered positional prefix. Multiplicity uses distinct matching occurrences. A positive
repeated-option constraint is existential, not an all-values allowlist; a denial catches a matching
occurrence anywhere. Positive grants require definite coverage of opaque values; negative grants
block possible matches. Anchored value globs distinguish `*` (no slash) from `**` (any character),
both including empty strings. Size/work exhaustion returns an error, never an authorization.

`permissions/grants.rs::normalize_tool_grants_access` normalizes all four vectors before runtime
card, wallet, or scope derivation. Each derivation memoizes one `get_tool_model_access` observation
per concrete tool name across those vectors; discovery is durable, so reconstruction uses the same
effective definition. Stored parents are already canonical and are not reinterpreted. Without a
definition, long names mean primary names and shorts are rejected; wildcard owners do not enumerate
the catalog.

### Durable discovery

`get_all_tools_access` and `get_tool_model_access` record
`SerializableToolDiscoverySnapshot { deployment_revision: Option<u64>, dynamic_tools:
Vec<SerializableMcpImportDiscovery> }`. On a live call,
`get_live_tool_deployment_state` selects the latest deployment containing the running owner's
component ID and component revision. It does not simply use the environment's current deployment,
and the selection does not permanently pin the worker.

Each dynamic item is the projected discovery metadata for one MCP import consulted, retained in
import order. Empty tool lists and exclusions are observations too. A named lookup visits imports
in order and stops once an import reports the requested name. On replay, dynamic observations are
used directly without MCP or OAuth. Fixed definitions are exact-rehydrated from the recorded
deployment revision: a missing revision fails permanently, while a transient registry retrieval
failure retries that same revision without making a fresh live selection. A snapshot with
`deployment_revision: None` is distinct from a selected deployment whose `dynamic_tools` is empty.

`SerializableDiscoveredTools` retains structured definitions in the binary durable payload.
Its public-oplog schema representation is JSON text containing those complete definitions:
encoding metadata's recursive schema trees as schema values would exceed Protobuf's depth limit.
MCP call Starts instead expose their already-typed input directly, without wrapping its schema
in another schema value.

Merge precedence reserves all native registered names first, including names not bound to the
agent. Dynamic tools cannot replace them, and an earlier import wins over a later import with the
same name.

### Dynamic MCP admission and execution

`resolve_tool_activation` turns a discovered MCP tool into a synthetic native activation using the
reserved MCP bridge identity. Admission freezes the complete projected tool JSON, protocol
version, exact deployment revision/import index/upstream name, compiled binding and metadata digest
in the entity activation. This full snapshot, not a later discovery result, drives execution.
The activation is filesystem-incapable and bypasses the installed native catalog; `mcp::invoke`
validates the frozen projection against its binding and runs it through the executor's shared MCP
transport.

The remote `tools/call` is a `WriteRemote` durable call. It consumes the ordinary derived
idempotency key derived from its own `Start`. The encoded remote response is
committed before projection, stdout publication, or best-effort 401 authorization feedback.
Consequently completed replay is offline: it decodes and projects the recorded response without
MCP, registry credential lookup, or transport use.

One pinned durable cancellation observer races the remote call, the presence observation and each bounded stdout write. A ready operation wins a tie; projection and required cleanup remain outside arbitration. A cancelled or discarded recorded remote call parks during replay rather than repeating the upstream operation, so the recorded observer selects cancellation at its original delivery boundary. Accepted stdout bytes remain in the stream journal. Cancelled responses reconstruct stdout with `ByteStreamFailure::Cancelled`, not clean EOF, and the bridge selects that terminal from its result before finishing the writer.

Because MCP `-32602` is ambiguous, projection performs a separate durable `ReadRemote` presence
observation after the committed call. It forces refresh of the exact admitted deployment/import
source. A crash or quota suspension can repair this read without resending the committed call;
completed calls remain recorded. Observed absence maps to `InvalidToolName`;
presence or a missing observation maps to `InvalidInput`. MCP `isError` response content projects
to a custom tool error. Fixed discovery exact-rehydrates the recorded deployment revision, whereas
dynamic invocation uses the exact source and projection frozen at admission.

Each live HTTP dispatch checks network authorization and the per-invocation limit before charging
the owner's monthly HTTP budget. Exhausting the invocation limit traps; exhausting the monthly
budget suspends the durable invocation without a remote request or an invented call terminal.

### Dispatch and ownership

`dispatch_tool_call` claims (replay, `EntityInvocationDurability::replay_tool_access`) or creates
(live) the entity invocation directly — there is no outer `Start { call-tool }` wrapping it. An
accepted call becomes an `OwnerToolOperation` (`prepare_tool_call`) and is executed by
`execute_accepted_tool_call` as a `ToolSidecarInvocation` driven by a `ToolExecutionTask`.

Native external calls use `AgentInvocation::ExternalTool`, not a synthetic guest method.
`Worker::invoke_external_tool` fences the owner fingerprint and resolves a coherent
`ToolActivationSnapshot` before ordinary queue admission. The snapshot is stored in the invocation
payload; retries attach to the accepted key before consulting deployment state. New admissions
use the revision folded from oplog status, even when the owner's Store is not loaded. An update
queued ahead of a tool does not change the binding already pinned at admission.
Registry resolution prefers the active deployment when it contains that component revision,
including after an environment rollback. Owners on revisions absent from the active deployment
use the latest deployment that contains their revision. Accepted invocation snapshots are unchanged.

Public REST, CLI and native invocation sessions address either an exact, already-existing real
owner or a component target for which the executor creates an ephemeral virtual owner. They never
silently create a named real owner. The typed input and success/custom-error result carry
materialized scalar schemas and values only: streams cannot be nested recursively in those values.
The only streaming tool attachments are optional byte `stdin`, byte `stdout`, and byte `stderr`
roots. Stdout and stderr have independent stream identities, cursors, terminals, cancellation, and
reconstruction; stderr bytes do not imply that the structured result failed.

MCP exports use the same native session path, always with a fresh component-backed ephemeral
owner. The authenticated compiled MCP definition supplies an expected deployment revision;
`prepare_external_tool_invocation` compares it with the selected activation before queueing.
The check also applies to an already accepted activation and scalar scheduling. A stale listing
cannot select historical activation state or reinterpret its input against a newer deployment.
MCP authenticates before dispatch and grants only Invoke on the exact fresh owner, not System
authority. Its finite stream adapter buffers at most 16 MiB independently for stdin, stdout, and
stderr while draining both outputs concurrently with stdin.

`worker/invocation.rs` drives `invoke_external_tool` through a registered `NativeToolTask` under
the same invocation start, deadline, principal/scope, tail settlement and committed completion as
methods. On an agent that is not serial, `spawn_export` spawns a Store task of the busy period,
scoped to the tool invocation's own key, that runs the same task inline
(`ExternalToolCall::run_in_task`), so its body overlaps the agent's methods and other tool
invocations, and a host error of the body names the tool invocation in the `Error` entry. Registering the task lets Wasmtime account for pending host I/O rather than reporting an
idle-store deadlock. Native dispatch uses the same entity boundary without an outer call-tool
`Start`; its root result is delivered directly, with no guest completion marker. Replay runs the
dispatcher again using the activation pinned when the invocation was accepted and reconstructs
completed bodies before checking the invocation result. Internal input/result envelopes carry
stdin/stdout/stderr as ordinary schema-value streams. Each Prepared Output mapping starts generic
pumping before the result exists; `materialize_result` later binds the same handles, without
re-registering or starting second pumps. The shared byte drains compare each channel's historical
bytes and terminal rather than republishing them. Execution and both drains run concurrently; only
after all complete is the structured outcome recorded inside the result envelope in the session
journal. Replaying changed bytes, terminals, channel identities, or structured results is rejected.
An `ExternalTool` result invalidates read-only method caches even when it contains a tool error:
the body may have mutated owner state before returning that error.

Tool owners use the accepted environment-scoped declaration, never an arbitrary exported agent
schema or a component baseline policy. The consumer `EnvironmentIdentity` supplies ownership;
an optional component identity selects executable code only. A standalone invocation persists
`OwnerKind::StandaloneTool` (wire value 2)
and a non-reserved tool type tag. Its T3 address derives from the environment, registered tool
type ID and invocation's unique part; that unique part is also its `InvocationId`. `Create`
records the consumer, tool name, command path, invocation ID, caller and full
`ToolActivationSnapshot`, including the immutable declaration revision and optional executable
revision. Fresh creation validates the expected deployment and canonical
command before Create. Pending derives its activation from the returned owner's winning Create
pin, never an independently resolved candidate. Before Pending is accepted, an expected deployment
revision must match that winning pin, including Create-only recovery and concurrent creation.
Already-accepted same-key retries retain the recorded invocation. Existing executor owners need no
activation discovery, including after a crash between Create and Pending. Raw named submissions
use the current registry command presentation before finding that owner; a changed alias target
selects a different invocation. Imported tool presentations come from current middleware, so
retained-owner routing needs no upstream discovery. Acceptance still requires committed Pending.
Another component or argument set at the same address is an idempotency conflict, not another
invocation.

Standalone management resumes the accepted owner's existing invocation through the ordinary
resume decision and reconstruction path. It requires the owner's fingerprint and rejects force;
it never enqueues a replacement invocation. Component-agent-only ingress still guards updates,
reverts and plugin changes.

Standalone nested calls use the accepted declaration's consumer-local reachability list. Each
new callee resolves its current declaration and records its own activation; replay uses that
recorded activation. The list is not a transitive deployment snapshot. Hosted bodies keep the
host agent's reachability and authority. A granted release without exact consumer wiring has an
empty nested list; publisher-local names and mutable publisher deployments supply no fallback.

The accepted declaration's `initial_permissions` initializes a deterministic local card. Its
recipient and filesystem owner name the consumer declaration, not the implementation component
or publisher. Environment-relative templates resolve under that consumer; agent/component-relative
templates fail. Host-only owners need no component metadata or Wasm memory. Hosted bodies retain
their agent wallet. Starter checks use the exact durable acceptance pin, including before Pending;
declaration View or Invoke grants alone confer no access to an existing standalone invocation.
Interrupt, resume and oplog reads require their independent management grants, without starter
or result-read authority.

The owner wallet excludes only the exact intrinsic initial card derived from its accepted standalone activation from registry liveness checks and wallet interest. Registry absence does not revoke this local card. An explicit MCP import `initialCard` replaces the intrinsic resource-host/port default, including when empty. Deployment derives and atomically persists an issued card against the deployer's delegation surface. Its activation retains that card's identity and parent IDs; the executor monomorphizes it without replacing its ancestry. Issued import cards remain registry-backed, so parent revocation or expiry removes their authority at the ordinary synchronization boundary. Unchanged imports retain the same issued card across reorder and redeployment without recreating revoked records. Same-ID local cards with different payloads and unrelated system cards also remain registry-backed. Scope roots always require registry validation, including a root with the local card's ID. Recorded removal and expiry still remove wallet membership; the local classification never reinstalls a card.

Standalone processor selection uses that pin: tool installations, then each middleware occurrence's
installations in chain order. Repeated environment grants share one checkpoint and use the first
descriptor and parameters. Status records membership only. New forwarding batches and locality
recovery use pinned descriptors, not component baseline plugins. Hosted tool entries stay with
the agent's processors. Standalone activation and deactivation are refused. Public Create and
confirmed checkpoint descriptions use the pin internally without exposing the activation.
Enrichment resolves the pinned descriptors once per batch; public oplog readers resolve them once
per page, including across search chunks. Guest enrichment of standalone Create projections and
checkpoints requires an oplog grant for index 1 as well as the supplied and divergence indexes.
Guest standalone page/search reads also require index 1, including incomplete-call repair. An
already-resolved identity is not authority to disclose processor parameters from its Create pin.

`RunningWorker::create_instance` selects the primary runtime from the Create activation before
loading an executable. Component and package tools retain the component's primary Store and
instance, including core initialization, but select no agent type or constructor parameters and
queue no `AgentInitialization`. Host and MCP-imported tools retain the actual owner context with
no primary Store or instance and no component executable load. Both variants retain filesystem
preparation, owner resources and concurrent-agent admission. Wasm middleware still instantiates
its own entity Stores. The pending invocation starts through the same live queue after preparation.

Standalone owners use durable mode, the normal recovery index, pending queue and scheduled wakes.
Their primary context and tool bodies reconstruct after loss; completed host effects replay from
the oplog. Pending and scheduled invocations can be cancelled. Fork, update, revert and snapshots
are refused; management reports `NotAnAgent` for both kinds of tool owner.

A permanent primary startup failure can leave the accepted standalone invocation without an
`AgentInvocationStarted` entry. Public invocation summaries report that invocation as failed,
and result reads expose the recorded startup failure, before and after reconstruction. The status
fold retains the failure's timestamp and oplog index, so later hints do not move its summary.
Ordinary agent recovery failures leave their queued invocations pending.

Finished standalone owners schedule `DeleteFinishedInvocation` under an address-derived UUIDv5
schedule ID, and loading a finished owner repairs that timer. Delivery checks the fingerprint
and finish timestamp plus the current `standalone_tool_invocation_retention` (default seven days),
then uses normal `Worker::delete`. A larger lifetime atomically reschedules the claimed action;
a smaller lifetime does not pull existing timers forward. An archive action on a deleted owner
does nothing.

Host-only execution shares the actual primary context temporarily with the native tool driver.
The interruption and suspension boundary includes parent settlement, supervisor/helper joins and
recovery of exclusive ownership. Cancellation marks primary stream teardown before destroying the
invocation future. A fenced stdin pump leaves its durable source open for reconstruction; a genuine
reader drop still cancels it. If the boundary ends with a shared context, an owned envelope retains the
selected trap or typed infrastructure error, retry policy data and stream obligation outside that
context. Preparation aborts before exclusive lifecycle hooks or readiness publication. The existing
outer loop disposes the generation before settling the envelope. A late pending interrupt keeps its
retry decision, permit-reacquisition flag and queue disposition; fencing and fatal oplog errors keep
priority. Typed stream-terminal storage errors remain infrastructure failures, not semantic stops.
Dropping the generation uses the same owner teardown and outer-loop reconstruction as a Wasm primary. Completed external calls
replay their recorded results; incomplete calls repair under their original Start and runtime
authority. The accepted declaration supplies configuration and processor selection; executable
metadata supplies no owner authority. Automatic snapshots remain disabled for standalone owners.

### Native host operations

`NativeToolContext<Ctx>` retains the real context through `SharedDurableContext`; it is not a dummy Store. Shared host algorithms use `DurableAccess` for synchronous context windows and owned state across awaits. `NativeReconstructionSpawner` owns their continuations for the current generation. Keep guest resource-table/Accessor wiring at the guest boundary, and native owned-value wiring at the native boundary; do not copy the durability algorithm to add a native frontend.

`custom_durable_call` accepts arbitrary `IntoSchema` input and schema-typed `Result<Output, Error>`, with `FromSchema` for replay. It records the dynamic function name and `HostRequest::Custom`/`HostResponse::Custom`, using the guest custom-scope registry and child checks. Completed replay skips the closure and its subtree; incomplete repair reruns the whole body under its original Start/key, including completed nested calls, as the guest SDK does. Reserve the root logical key position even when replay skips the completed body, so the next root call retains its identity. Calls inside a custom body must not consume that root sequence. The inner result is durable; an outer error leaves repairable work incomplete. Remote deduplication still requires peer support for the key, and the closure must enforce operation-specific authorization using its captured `AuthCtx`.

Native `send_http` uses `send_with_durability` and `HttpConsumeBodyTask`, not a second HTTP recorder. `HttpSendAccess` separates guest resources from native owned requests and responses. Both paths retain permission/quota checks, managed headers, request-body recording, retries and response-body resumption. The native frontend buffers request/response bodies, returns filtered trailers, and returns body errors instead of a successful partial response. Native sends are cancellable; their drop guard closes the span even if the context survives. Request versions are restricted to HTTP/1.1 and exposed response versions normalize to HTTP/1.1 because the WASI head records no transport version. This frontend does not expose streaming HTTP bodies or every WIT resource method.

Native `open_file`, `NativeFileReader` and `NativeFileWriter` use the guest descriptor routing, P3 stream tasks, permissions, per-chunk effects/acknowledgements, generation handles and recorded filesystem order. They do not mutate host paths directly or hold an owner-wide lane. A native call can overlap async guest invocations on the same filesystem. Reconstruction rebuilds both sets of effects in recorded order. Descriptor rights and filesystem capability checks remain mandatory. A cancelled native read retains pending bytes for the next read; writer finish drains an accepted pending acknowledgement before closing. Keep typed filesystem errors rather than converting them to formatted strings.

`FilesystemGenerationHandle::call_when_ready` can wait between replay drain and resident publication without holding a call lease. It retries refused admission only, never an admitted backend effect, and retains the invocation's drain boundary. Only completed reconstruction of that same generation releases the wait; invocation closure or generation sealing wakes it with refusal.

A refused stream commit poisons its producer even when storage accepted the batch but did not return a successful receipt. The poisoned attachment cannot certify publication of its stored terminals. Infrastructure failures abort that attachment with a typed gRPC status after its queued frames, rather than sending `Finished` before open streams terminate or silently closing the response. Start and resumed attachments use the same transport path, and the status retains the existing `WorkerExecutionError` wire details. A fresh attachment reconstructs committed terminals and session completion from history; ordinary invocation failures still publish stream terminals before `Finished(Failure)`.

Secret-bearing success and custom-error responses pass through the durable
`GolemToolResponseSecretHoldAdmission` read. Completed replay restores its recorded allow/deny
decision rather than consulting current permissions; incomplete admission checks permissions
after returning to live. This accessor call is cancellable because the guest-facing tool APIs
also use it. Guest cancellation must record a cancellation terminal, not abandon an admission
`Start` as incomplete work. Responses without secrets need no admission call.

Entity bodies (tool sidecars, middleware chains) run in their own Wasmtime `Store` but have **no
oplog of their own**. `durable_host/entity.rs` is the "durable owner-oplog boundary for transient
entity bodies": `EntityInvocationDurability` wraps a `DurableCallSession<GolemEntityInvoke,
LeaveIncompleteOnDrop>` in the owner's oplog, and its `Start` index *is* the entity invocation ID.
Its terminal is an ordinary `End` or `Cancelled` (cancellation). An allowlisted permanent guest
instruction trap records `End` with `body_execution: Trapped` and `RemoteInternalError`; other
trap paths retain owner recovery. Every host call the body makes records its own `Start` in the owner oplog
with `parent_start_index` pointing at its enclosing scope — normally that entity `Start`
(`durable_host/concurrent/call.rs`).

A body cancelled live can leave a `LeaveIncompleteOnDrop` call in flight: its `Start` precedes the
body's `Cancelled` and has no terminal. That is the one incomplete `Start` settled history may
keep. Replay re-runs the body and aborts it only after it claimed every call it recorded
(`coordinate_entity_reconstruction`): closed calls return their recorded results, and the
in-flight call is claimed and waits without being repaired, so the abort drops it at the same
point the live cancellation did. A later claim, positional read or stream read of the body
waits until the abort; work under the body after it settled, such as the disposal of its
resources, is decided as for any settled body. A body that returns with a recorded call
unclaimed is a divergence.
Nothing is folded, repaired or appended. A body cancelled by the live caller during an
incomplete replay (`IncompleteCancelled`, `IncompleteLiveAdmissionCancelled`) is not covered:
the cancellation stops it before it re-claims its calls.

`OwnerExecution` (`worker/instance/mod.rs`) is "the durable execution stream shared by every Store
belonging to one owner": entity Stores clone the primary's `ReplayState`, which shares the cursor
rather than opening a second cursor over the same oplog, and `HostedInstance::invoke_scoped` runs
one entity export and then destroys the body `Store`.

Admission derives an entity seed from the active caller key and the call's physical `Start`.
`EntityInvocationScope` installs the seed in the body context. Reconstruction
retains call identity rather than assigning new positions to completed calls.

Tests: tool-discovery crash recovery and
`tool_streaming::entity_generated_key_replay_reserves_position_for_incomplete_http_retry` use real
reconstruction and count upstream effects as well as attempts.

### Pinned middleware traversal

Ordinary tool clients use native async `tool-rpc.invoke-and-await` for nested work. The pending import owns cancellation: abandoning it cancels the nested operation, without a public future resource or batch-result API. Drive the wait, every output reader and any open stdin writer concurrently. Closing an output reader cancels that attachment's consumer role, not the operation. Completed replay retains the recorded terminal; cancellation does not undo completed effects.

`tool/execution.rs::observe_tool_invoke_plans` separately records guest receipt of nested and middleware results. Its cancellation owner is armed before replay request validation and remains armed through result projection. Replay resolution transfers the unique claim synchronously to an attributed Store task, so guest cancellation cannot destroy the consuming resolver. The task resolves history before selecting cleanup: a recorded terminal is preserved, and an incomplete observer can record cancellation only at the natural replay tail. This cleanup cancels only observation; the nested import or explicit middleware cancellation owns the tool operation. Whole-Store teardown and tool-trap disposal leave incomplete observers for reconstruction. Explicit validation, resolution and storage failures remain traps.

`tool-rpc.trigger` and `tool-rpc.schedule` instead admit independent top-level work and return the shared `invocation` resource from `golem:agent/host@2.0.0` after durable acceptance. They are not detached nested children. Dropping the handle or abandoning its result wait only detaches observation. Its explicit `cancel` withdraws pending work and records a cooperative cancel request for running work. Trigger may accept finite stdin, but neither operation accepts stdout/stderr attachments, and schedule accepts no stdin. Structured stream values require native nested invoke-and-await.

Agent, tool and middleware host operations use `golem:core/types.rpc-error`. The `invocation-output` variant carries only successful agent or tool values; `invocation.await` returns terminal failures in its outer result. Declared tool failures retain their typed name and payload in `remote-tool-error`. The await boundary authorizes secret holds in either a successful value or a declared error before recording the result. Delivery encodes resource handles in the receiving context, also during replay. The internal tool execution/oplog error remains tool-only; its boundary conversion preserves every case, with unit cancellation projected as `cancelled("tool invocation was cancelled")`.

A tool result reaches a guest caller as a bare value, like the result of an agent method:
`invocation.await` and `tool-rpc.invoke-and-await` return no schema, and the host does not compare
the declared result with the one that the caller expects. A generated client decodes the value as
the type it was built with, a discovered client validates it against the discovered result, and a
dynamic client returns it as it is. A declared tool error keeps the schema of its payload, and a
middleware still gets and returns typed results.

The `End` of an await records the value and names a `ToolResultContract` entry of the awaiting
owner. An await sends the digests of the contracts that this owner's oplog holds, at most 64, and
the target leaves a contract with one of these digests out of its answer. A left-out contract that
the owner does not have is an error. Replay returns the recorded value without reading the
contract. Tests: `an_agent_gets_the_contract_of_a_repeated_tool_result_once` in
`tests/tool_streaming/standalone_and_ephemeral_owners.rs` and
`tests/tool_streaming/trigger/updated_await.rs`.

The root entity request records the complete resolved universal → monomorphic → leaf plan once.
Each descendant request stores only the root `Start` and plan position; replay loads and validates
the root payload rather than re-reading a changed deployment. Every occurrence records the
original principal and typed static installation parameters. Component and host-implemented leaf
tools use the same terminal dispatch path.

The host-owned `underlying-tool` has no guest constructor and is bound to the next position only.
A middleware may invoke it zero, one or many times, including overlapping starts. Each
`underlying-invoke-result` independently supports `get` and `cancel`; dropping the resource is
observer cleanup, not cancellation. `tool/boundary.rs` projects monomorphic inputs, results and
custom errors through the recorded compatibility edge; a universal boundary is identity.

Each start receives a fresh body Store while sharing the owner's replay state. Stream-bearing
typed results retain durable stream mappings while the producer and durable session remain alive
until materialization settles (`tool/streams.rs`). The typed outcome is exposed only through the
entity completion; there is no separate early-result observation call. Scheduling still uses each
layer's own filesystem capability.
The durable session of a typed tool invocation is internal: the owner holds it locally and no
transport prepares or attaches it, so it has no `Prepared` or `Attached` records. A body that drops
an unread typed input, as a cancelled body does, journals its consumer cancellation in the
session's own runtime epoch (`StreamSession::cancellation_epoch`); sessions with a transport
attachment cancel in the epoch of that attachment. The cancelled invocation then finishes the
session with a failure. Test:
`tool_streaming::cancelled_typed_tool_with_an_input_stream_fails_its_session_live_and_after_restart`.
Underlying stdout uses the ordinary writer path. Forwarded typed stdin preserves item failures;
Store or executor loss stops resident drains without recording EOF. Reconstruction recreates
producers and consumers from durable registrations and offsets. Normal operation settlement
finalizes its input/output session, canceling any unread input rather than leaking the producer.

Handler return closes descendant admission. Starts already admitted remain operation-owned and
must settle before the full parent operation completes; dropping an observer or returning from
a handler is not operation cancellation (`tool/operation/mod.rs`). The entity `End` records body
completion, not full descendant settlement. A forward-only parent may record its `End` first to
release nested filesystem work; its resources and admitted children remain retained.

### Reuse of tool results

`durable_host/tool/caching.rs` reuses the result of a tool call on the same executor; the entries
live in `worker/tool_result_cache.rs`. A command takes part if it is `read-only` and declares a
`cache-ttl-nanos`; `idempotent` alone is not enough. A call with stdin, stdout or stderr, a typed stream, a
host-managed value (secret, quota token, card) in its input or result, or a scope card runs its body
every time. Only a successful result is stored.

- **The key** is `ResultCacheKey::tool` (`worker/read_only_cache/mod.rs`): environment, agent whose
  files the tool uses (none for a standalone tool), tool, digest of the called layer and every layer
  inside it, command path, input, env overlay, request authority and caller.
- **The freshness** (`ToolResultFreshness`) is the state that a body can read without the host
  seeing it in the call: the filesystem generation with its count of changes, the generation of the
  owner's wallet, and the count of finished mutating invocations. An invocation that drops the
  read-only method cache drops the tool results too, except a hosted call of a read-only command
  (`InvocationExecutionState::reads_with_tool`), which would drop its own result. The settlement of
  a mutating method drops them again, because its background work can call tools after the result
  was recorded. A task that a mutating method leaves waiting can run again during a later
  invocation. The close of the method marks it (`Invocations::mark_late_writer`), and the first
  invocation that begins after the task ended drops the results once more. A result that a method
  got is thus not reused after the method and the tasks that it left end. An external effect of a
  method that still runs does not drop a result. `settled_tree` returns nothing while a call that
  can change the tree runs, and the wallet returns nothing while the card event connection is lost.
  The body then runs and its result is not stored. Every reconstruction makes a new filesystem
  generation, so no entry is reused after it. A secret that a body reads is not part of the
  freshness; the documentation tells authors to omit the TTL when a rotation must take effect at
  once.
- **Memory.** The first stored result creates the cache. Each stored result, and a sweep every
  `cache_eviction_interval`, remove the entries that expired or have another freshness. The sweep does
  not synchronize the wallet: it removes all entries when card events are queued or a card expired. It
  also removes those not used for `max_entry_age`.
- **Lookup** is in `execute_accepted_tool_call_inner`, after authorization and after `Start`, just
  before the body would start. Thus a refused caller never reaches it, and a cancel that already won
  the operation keeps its cancelled terminal. A hit records an `End` with `body_execution: Skipped`
  and the reused result. Replay returns that terminal and never reads the cache.
- **Store** is after the `End` of the body is recorded and before the caller sees the result, and only
  if the freshness is the same as at the lookup. Concurrent misses both run.

Each middleware layer is its own tool call and looks up its own result. A layer has a key only if it
and all layers inside it declare `skip-on-cache-hit`; the recorded plan keeps the flag. The result of
a layer is stored only if the layer called the next one, and every such call had a reusable result
(`NextLayerCalls`). It expires with the first of them. The tool decides whether results are reusable;
a TTL on the command that an adapter presents can only shorten the life of the result. Skipping a
layer also skips the authorization of its call to the next one, which is safe because each change of
the wallet, an expired card included, changes the freshness.

The authority of a hosted call is recorded in its `ExternalTool` payload, because the call can start
after a restart; it is not part of the comparison of requests with the same idempotency key.
Middleware passes the authority of its own call on in memory only. A body that resumes after a
restart has none, so its next-layer calls do not use the cache.

### Owned operation state and settlement

The owner state is `Open`, `Unloading`, or `Failed { winner, cleanup }`. `Unloading` fences physical admission without selecting a logical failure. An independent failure can still win during unload, but a tool's `select_trap` refuses closed admission. The first selected owner failure remains authoritative. These transitions use the existing owner state lock and notifications; there is no new coordinator or lock.

Per-operation body admission (`Staging`, `Running`, `SettledWithoutBody`) and the terminal winner remain distinct. Private state transitions own paired mutations and watch publication, so callers cannot update one half and publish the other later. An operation is `Staging` from its acceptance until its body starts; `SettledWithoutBody` is legal only from `Staging` and is not evidence that a body started.

A checked match produces a borrowed `OpenTerminal` capability, and the ordinary reservation consumes it. The capability borrows the operation state under the owner mutex and cannot outlive that access. There is no automatic `Drop` rollback. These type-level rules replace transition assertions, not the existing lock-poisoning convention or unrelated error handling; they do not make the whole executor panic-free.

Ordinary or cancelled terminal selection is reserved before terminal persistence. After commit, the winner publishes before parent preparation. The body's call-graph registration stays until its filesystem close finishes; failed preparation leaves it for owner cleanup. Registry removal ends operation ownership: a surviving cloned handle observes the result but does not keep the operation registered.

Shared terminal resolution returns an error for invalid state or inactive registration instead of panicking. A mismatched resolution never replaces the selected winner. Settling an active nonterminal operation returns an error without unregistering it. Settling an already-removed operation is an idempotent `Ok(())`, including through a surviving clone: removal is authoritative. Valid settlement of an active terminal operation removes the registration and notifies waiters before draining the detached lane; preparation failure still leaves the lane for owner cleanup.

At the finished-body handoff, a separate executor-tracked retained task owns the Store/context
and slot registration. Completion resources carry commands and a destruction join, never the
Store. Normal preparation runs before terminal resolution; permit release precedes descendant
settlement. Fencing cancels retained work both while idle and inside preparation or consuming
settlement. Observer loss and executor shutdown also reclaim it. Cancellation drops the callback
future first, then the Store/context. Retained cleanup then closes the invocation's filesystem
admission and joins its admitted calls and descriptor closes before dropping the registration.
Abandoned writes and late opens retain invocation leases through completion and close; draining
one invocation does not seal its siblings. Registration destruction is the sole slot-removal event.
Explicit failure release requests disposal and joins cleanup before it ends the body's call-graph
registration. If the observer drops the completion resources, retained cleanup owns that
registration until drainage finishes. A canceled destruction join keeps its handle; a completed join removes it even on error.
Normal settlement never runs on the disposed Store. Executor shutdown and a retained callback's
Rust panic can bypass asynchronous drainage. Isolated permanent guest traps destroy the physical
Wasmtime Store but retain its original `Ctx` for cleanup.
The invocation-local trap-disposal marker transfers unfinished non-cancellable host calls and
pre-terminal guards to durable cancellation cleanup. Accepted initiation tasks remain owned until
their `Start` and cancellation settle. An already-submitted terminal keeps its selected outcome.
Open database transaction resources close through their typed transaction `Drop` path before
the original resource table is cleared. The context-owned filesystem preopen is released too;
it retains an invocation lease outside the table. Filesystem calls and descriptor closes drain
before the trapped result releases the lane. This is resource cleanup, not rollback of completed effects.
Disposal records no entity terminal or EOF and does not turn a stuck synchronous destructor into
success.

Before component construction starts, the invocation task owns the body's filesystem scope.
Canceling construction or an active body drops its context or Store before closing admission and
joining admitted calls and descriptor closes. Native construction/setup failures and active
cancellation follow the same order. The task retains its slot and call-graph registrations throughout
drainage. A body abort cancels a child token without tearing the drain task; lifecycle fencing
cancels its parent and therefore both body and retained Store. A late body abort leaves completed
resources available for preparation and settlement. Cancellation preserves an already-selected trapped terminal.
Once a body result is observed, `EntityBodyFinalization` prevents local reconstruction abort from
discarding pending settlement, cleanup or failure election. Owner lifecycle cancellation remains
separate and is not shielded by that handoff.

The selected failure's cleanup runs in an owner-retained task, not a Store-spawned task. Its explicit states are:

- `Unassigned`: no cleanup owner has been assigned.
- `AwaitingClaim(owner)`: cleanup is assigned and awaits that owner's claim.
- `Claimed(owner)`: the owner has claimed cleanup but has not started it.
- `Running(owner, retained join)`: cleanup has started. This includes waiting for other operations after the cleanup callback returns.
- `SettledSuccessfully(retained join)`: cleanup and the required operation settlement succeeded.
- `SettledWithError(retained join)`: the failed join remains available to repeat observers.
- `Aborted(owner, retained join)`: panic or abort retains both the owner and failed join.

The consuming `OwnerFailureCleanupToken` binds the issuing `Arc<OwnerToolOperations>` to a private per-claim identity and carries that claim's exact failure winner. `token.start(cleanup, wake)` consumes the token and creates the only `RunningCleanup` capability; completion consumes that capability. Shared joins only observe the retained result: they cannot start or complete cleanup. Every completion follows the spawned cleanup path, including tests; there is no direct-completion receipt. `CleanupOutcome::Settled(Result)` distinguishes an ordinary success or error after operation settlement from `CleanupOutcome::Aborted(error)`. It replaces the result/settled-boolean pair, so invalid combinations cannot be passed to completion.

The token's `#[must_use]` warns about an ignored token; it does not guarantee that cleanup runs or prevent explicit discard. Dropping an unstarted token leaves cleanup `Claimed`, with no task or failed join. If no operations or tracked failure continuations remain, the owner can still begin a new generation. Discard does not run cleanup, roll back the claim, or add a reset fence.

Once `PRIMARY` cleanup starts, it remains interruptible, including after panic or abort. Tool-origin `Running` and `Aborted` cleanup is not interruptible. Error and abort joins remain repeatable and prevent generation reuse; neither replaces the selected failure nor authorizes successful primary completion. Ordinary cleanup errors still wait for other operations before waking the primary.

Destroying a healthy ancestor Store may drop its result observer but cannot drop the global settlement wait or primary wakeup. Replay-generation reset and owner retirement join the retained result. Wakeups use the original execution's channel, and host waits subscribe before checking the settled-failure latch so a late subscriber cannot miss completion. Store-liveness rules, entity terminals and oplog recovery stay unchanged.

Trap selection retains a host-classified `TrapType::Interrupt` with its exact interruption kind.
The native host adapter still reports that trap to the operation owner. A previously selected
lifecycle failure wins instead; a later lifecycle candidate cannot overwrite the selected trap.
Closing admission during ordinary unload alone elects neither candidate.

Resident unload waits for the current `OwnerToolOperations` registry to become empty only after
primary runtime destruction, filesystem drainage, final metering and scheduler-permit release,
and before filesystem deletion and successful unload. This is registry settlement, not a join of
every supervisor; entity and lane barriers still own physical drainage. `begin_generation` remains
strict and rejects active operations. `EntityFence::drain` must not wait for the registry because
its caller can itself hold an operation. The unload deadline observer can report `CleanupFailed`
while module-owned cleanup continues, and early metering errors can report before the registry
wait; neither permits successful reconstruction. Startup cleanup without a resident owner has no
registry barrier.

### Native bodies

Native tools use the same owner-oplog entity boundary with a retained worker context instead of
a guest Store. Their implementations call the existing durable host helpers. After the body,
`invoke_native_tool` attempts parent settlement and checks pending attachment admission rejection
before encoding a terminal: catching the host error cannot turn a rejected admission into success.
Otherwise an infrastructure/body error takes precedence over a simultaneous settlement error;
settlement errors replace only successfully executed bodies, including declared tool-error results.

The native authoring macro injects `golem_native_tool::NativeToolCancellation` separately from
command input. `NativeToolAdapter` forwards the caller's cancellation signal through an
observation-only handle (`is_cancelled`, `cancelled`). It cannot cancel the caller or siblings,
does not undo effects, and does not guarantee cleanup will run. Completed replay has no live
cancellation source: the handle reports false and its cancellation future stays pending.

### Why completed bodies re-execute

A tool body is not a plain host call whose result can be replayed from its `End`. The entity
`Store` attaches to the **owner's** `AgentFilesystem` generation
(`OwnerRuntimeResources::filesystem_generation_handle`, `worker/instance/mod.rs`), so every file the
body reads or writes is the agent's own state. Replaying the agent must therefore rebuild those
filesystem effects, which only re-running the body does; the recorded terminal is then used to
*validate* the reconstruction and to hand the recorded result to the owner. External effects made
through durable host calls inside the body are not repeated: they replay from the owner oplog.
Bodies run at once, so replay applies their file operations in the recorded order (see
Scheduling).

### Execution modes

Replay chooses one of three `InvocationExecutionMode`s (`golem-common/src/model/entity.rs`) from
`replay.has_visible_terminal(start_index)`:

- `ReplayingCompleted` — `invoke_tool_sidecar` (`tool/mod.rs`) still calls the sidecar's guest
  export (`guest.call_invoke`) so the body re-executes from recorded inputs; its durable host
  calls are replayed from the owner oplog, so no completed external effect is performed again.
  `drive_owned` (`entity.rs`) releases the recorded terminal only after that reconstruction
  validates against the claim (`StartClaim::tool_invocation` in
  `durable_host/replay_state/claims.rs` matches the accepted `GolemEntityInvoke` or a recorded
  `GolemToolInvocationRejected` by `parent_start_index` and the invocation id of the dispatching
  guest import). The
  test oracle is "no repeated external effect", not "no second guest call". One exception:
  `execute_accepted_tool_call_inner` first checks `recorded_terminal_owned`; a terminal whose
  `body_execution` is `Skipped` (admission was rejected before the body ran, e.g. an attachment
  upgrade hitting `ResourceExhausted`, or the call reused an earlier result) is returned by `execute_recorded_skipped_tool_call` with no
  guest call at all (`tests/tool_streaming.rs::incomplete_tool_replay_persists_attachment_upgrade_rejection`).
- `ReplayingIncomplete` — a `Start` without terminal switches the body to live and completes it
  under the *original* `Start` index; `enter_incomplete_live_repair_before_body_owned` avoids
  deadlocking the primary's own transition. For a filesystem-incapable asynchronous invocation,
  startup with recorded scope descendants does not return its execution handle until the
  reconstructed body has started or the operation has settled without a body. A completed parent
  can therefore finish without leaving an admitted child body that has reconstruction work but
  has not started it. An empty replay-visible scope stays asynchronous: waiting for its replay-tail
  resolution here could depend on later caller work that admission itself must allow to proceed.
- `Live` — ordinary recording.

### Fences and admission

Completed reconstructions are fenced: `HistoricalReconstruction` / `ReconstructionClaimState`
(`durable_host/concurrent/replay.rs`) keep `PendingReplayToLive` fail-closed until every active
body has validated
(`replay_state/tests.rs::primary_publication_requires_completed_reconstruction_validation`,
`tests/tool_streaming/mod.rs::incomplete_custom_durability_waits_for_completed_reconstruction`).
An incomplete tool entity must additionally be admitted by
`OwnerToolOperation::activate_live_attachment_memory_accounting` (`tool/operation.rs`), which
returns `Admitted` or `ResourceExhausted`, before `ReplayToLiveRole::NonPrimary` sets the entity
Store's `local_live_tail`; completed replays reuse historical memory charges and bypass current
pressure (`completed_tool_replay_bypasses_current_attachment_memory_pressure`,
`incomplete_tool_replay_persists_attachment_upgrade_rejection`). Attachments
(`tool/attachment/`) are in-memory stdin/stdout endpoints and are recreated, never preserved.

`tool/attachment/state.rs` separates terminal selection from publication. `Open` has no selection;
`OwnerReserved` holds the owner's selected terminal before acceptance; `Appending` holds an accepted
terminal awaiting its append and publication. `RecordedPending` restores an exact terminal and
`End` index while publication is pending. `Available` carries either `Local` (no recorded `End`) or
`Recorded(index)` provenance; availability alone does not prove an oplog commit. Owner acceptance
can promote a reservation or local terminal to `Appending` without replacing its cause or resetting
`failure_item_delivered`. Restore derives that bit from the matching observed terminal index and
rejects conflicting recorded selections. A late publication capability uses the current selection
after restore and preserves its delivery bit, rather than reviving its old cause or delivering the
failure item twice.

Visibility, fencing and memory remain independent. `AttachmentMode` exposes chunks in `Live` or
`CompletionPublished`, and terminals in those modes or `TerminalOnly`; readers also require an
`Available` terminal and respect unpublished queued chunks. `owner_fenced` blocks further acceptance
and publication; fencing preserves an available terminal, otherwise supplies a local cancelled
terminal, not a new durable effect. Terminal availability alone does not release byte charges.
Queue drainage, in-flight transfer and existing discard/teardown paths own that release.

An admission refusal records its exact demand in `SerializableToolOperationTerminal`, independently
of the returned tool error. The demand is a typed Start claim, a validated recorded-entry index,
a positional request, a session input read, or an attachment disposal. Replay prefers recorded
effects and reproduces a refusal only at the missing demand. Start probing and claiming share the
cursor lock. Positional demands reproduce refusal at their recorded observation boundary.
Input tasks capture the session binding, read ordinal and observation class before spawning;
recorded consumer observations bypass missing-source admission. Concurrent missing demands wait
on the operation's existing watch channel without retaining the Store or cursor.

Live admission refusal preselects the ordinary terminal before persistence. Recorded refusal does not: historical refusal is sticky evidence, not a live ordinary-terminal reservation. It prevents later cancellation from replacing the refusal but still lets a reconstructing child elect an independent owner failure. Cancellation selected before observation wins. Finalization distinguishes a caught admission error from an unrelated body or cleanup failure; a caught error cannot turn refused admission into success. Refusal does not wait for the complete output subtree before returning: the body may need to catch the error and continue to regenerate that subtree.

Empty attachment admission does not latch live; it leaves the later attachment admission decision open.

Explicit attachment constructors register owner-relative identities in the shared replay state.
Their producer calls use ordinary durable-call envelopes with lengths, digests and exact outcomes,
not byte bodies. `AttachmentInputProducer` records consumed payloads through
`PrepareAttachmentObservation` and `InputObservationDelivery`. Guest reads reserve their boundary at
actual consumption; host pipe reads commit their observation before handing bytes to transport.
A durable owner's guest read observation is append-only, like a `CompletionDelivered` marker: the
next commit of the owner oplog persists it as part of the prefix, and invocation settlement commits
any remainder. No later entry can become durable without it, and a crash before that commit leaves
no record, so recovery reads the chunk again. Ephemeral owners still commit each guest read
observation immediately. Attachment writes and terminals are `WriteLocal` calls and follow the
ordinary commit rule: their `End` is appended before the bytes or terminal are published, and it
becomes durable with the next owner-oplog commit (the operation threshold, a host read, a remote
effect, or invocation settlement). Because every reader's observation follows that `End` in the same
oplog, no durable prefix holds a read without the write it observed; a crash before the commit loses
both, and the body regenerates the write.
The host boundary is the adapter take, not the downstream tool's later consumption. Direct component
stdin uses the same producer adapter. `NativeAttachmentInput` records at the host return boundary.
The stdin of an external call has no attachment when the body is a component: the body reads the
durable session input itself, and its guest reads are consumer journal records with the body as
their observation parent (see the `SessionJournal` paragraphs under Fences and admission). A plain
`AttachmentConsumer::read_next` or `AttachmentWriter` does not itself journal bytes or operations.

Replay serves historical reads from their payloads and validates regenerated producer arguments
against metadata. Accepted unread output is restored before acknowledgment delivery and before
completed-cancelled entity destruction. Crossing a read reconciles its resident ranges; scan-ahead
alone grants no capacity. Snapshot eligibility uses the same attachment registry: open producers,
consumers, guest stdin-closure watchers and pending regeneration block a cut that would skip their
history. Cloned asynchronous watcher waits retain that lifetime; internal observers alone do not.

Semantic writer abandonment and rejection enqueue an owned terminal receipt through the existing
cleanup queue. Live selection is synchronous; publication follows the terminal's append. Generic
Rust destruction and runtime teardown record nothing. Retained terminal effects restore at their
crossed replay boundary even if their host-call waiter no longer exists. Missing-terminal repair
waits outside cleanup drains so reconstruction can still make progress, and retries if the replay
target grows. The context registers these admission jobs synchronously in a separate owned task set,
reusing `NativeReconstructionTasks` and `WorkerTasks`, not Store tail activity. Successful
completion drains cleanup, joins admissions, then drains their handoffs before publishing its
terminal. An agent method or constructor that records its result at the export's return does this
at the end of its drain, before `AgentInvocationSettled`. The primary does not join before consuming a historical Finished; successful replay exit
also drains pending disposals. A failed entity body closes and aborts admission jobs, but still
joins already accepted terminal publications and native accepted-write reconstruction. Later
destructors and unaccepted queued disposals cannot start repair in that failed context. Context
destruction transfers abort and join ownership to the existing worker task scope. An exact recorded
disposal refusal takes precedence over a later owner-finalization terminal: that terminal does not
prove the requested disposal succeeded. Other retained disposals stay no-ops.

`HistoricalAttachmentWriteJob` captures the durable-call preparation, invocation ID and argument
ownership before spawning. Accessors reserve the guest import's ID through the existing import-order
check. Native calls reserve an ordinal synchronously under the entity invocation's anchor; their
continuations retain that ID rather than reserving one when polled. Claims use invocation IDs;
attachment writes, terminal operations and stdin waits separately validate their recorded requests.
A retained typed read can back the regenerated write after its complete request digest
matches; otherwise the job retains charged inline bytes. The job validates the recorded acceptance
and publishes reconstruction independently of the caller's acknowledgment future. It returns the
existing completion token; discarded or delayed acknowledgment does not retain the original argument.
Incomplete entity activation waits for the same reconstruction obligations before closing historical
memory reservations.

Custom durable invocations own reconstruction of their observational effects. A completed custom
invocation returns its recorded result without rerunning nested tool calls. An incomplete custom
invocation reruns its body live, not by replaying the old observational descendants. The attachment
index excludes both kinds of custom subtree from executor-owned reconstruction obligations, using
structural parents and observational owners transitively. It keeps their physical metadata and
consumer payloads for validation. Ordinary sibling writes remain fenced even before they are claimed.

Historical consumer hydration uses one slot per reader, independent of producer admission. The slot
is acquired before download and follows the prepared item through the channel and offered buffer
until transfer or destruction. Native reads release it at synchronous return. The declared body
length must fit the recorded attachment capacity before download. Raw range validation uses a
separate shared slot so it cannot wait for a consumer that is itself waiting for a producer result.
These slots bound adapter-owned bodies, not storage codec scratch or downstream allocations.

Attachment read identity belongs to the invocation that introduced the reader binding, including
when later methods retain or transfer the reader. After a cut deletes its physical observation,
the replacement references the original logical outcome and payload without copying bytes. The
replacement may be a host pipe or a guest read regardless of the deleted boundary's class; its
attribution and attempt belong to the new physical consumption. A surviving boundary must still
match its exact class, attempt, attribution and replay position. Hydrating an original payload does
not establish a surviving boundary: a zero-cancelled guest preparation can transfer to a host pipe
without consuming a value ordinal. Both paths retain the ordinary observation receipt and cleanup.

Entity admission classifies a recorded `Start` as completed or incomplete without changing
history. Recovery repairs an eligible incomplete call at that `Start` and preserves completed
sibling work. A nonresumable handle reports typed loss instead of silently replaying unsafe
session traffic. Application code explicitly opens and initializes a new session; loss does not
prove an earlier write was undelivered. SDK sagas compensate and loop in guest code, retaining
earlier attempts and compensations. External operator revert/fork uses validated cuts and does
not undo effects at a remote peer.

`AcceptedToolCall::attachment_counterparty` separates two attachment protocols. A guest
counterparty shares the body's causal lane: filesystem-capable guest tools retain EOF stdin
staging before body execution and publish stdout only after the body terminal and lane return.
A native external call has a `SessionJournal` counterparty. Its root byte streams
are independent of the guest lane, so stdin and stdout are configured live and EOF staging is
skipped; entity-slot registration, owner-lane acquisition and handoff are unchanged. This avoids
deadlocking a filesystem-capable body behind a session stream whose progress does not use its
lane.

The stdin of a `SessionJournal` call has no attachment when the body is a component.
`NativeToolTask::run` passes the `DurableInputEndpoint` on (`ToolCallStdin::Durable`), and
`invoke_tool_sidecar` builds the body's stdin reader on it in the body's Store
(`ToolBodyStdin::Durable`, `DurableToolStdinProducer`). What the body's guest takes is its own
recorded guest observation, so stdin keeps its place among the body's other recorded calls in a
replay; `streams.md` has the rules of that reader. There is no host task, no buffer, no
attachment memory charge and no attachment metadata for this stdin, and `stdin_controller` is
`None`. A body that forwards this stdin to another tool is read by the host there, with host
records. A native body (`EntityActivationSource::Host`) keeps the attachment: after acceptance,
`create_native_underlying_stdin` starts the host task that reads the durable input and fills it.
That task's reader cancels the input when it is dropped, and a cancel that the client sends
reaches the tool as `cancelled`, not as a clean end. The records of a component body's reads keep
the session's attribution, so the scope projection in `has_visible_scope_descendant` does not see
them; the cursor's decoded `stream_observations` do, and an incomplete body with a recorded read
of this stdin is run as a started body, not through the empty-scope shortcut of
`enter_incomplete_live_repair_before_body_access`.

### Scheduling

`EntitySlot` (`worker/entity_slot.rs`) only registers active invocations and "never grants
execution". `OwnerLane` (`worker/owner_lane.rs`) holds only the owner's call graph: each
invocation's parent and lineage, and the invocations it waits on. Every tool body, filesystem
capable or not, is registered at its acceptance and starts at once with live attachments; no
lane serializes bodies, and no per-owner bound limits how many run, beyond executor memory
admission. A synchronous call from a body back into its blocked owner must pass
`OwnerLane::ensure_synchronous_owner_call` and is otherwise rejected with `WouldDeadlock` instead
of hanging; asynchronous owner calls are allowed. `permanent_tool_guest_trap` in
`worker/invocation.rs` isolates only its fixed Wasm instruction-trap allowlist and uncaught Wasm
exceptions. Typed quotas,
policy exhaustion, `WorkerOutOfMemory`, infrastructure and lifecycle failures retain owner
recovery even when the retry decision is exhausted. Supervisors independent of the caller Store
cancel a failed parent's descendants, preserving selected outcomes and unrelated siblings.

Replay re-executes trapped bodies and recorded host calls, rebuilding shared filesystem effects
and partial stdout before validating the exact terminal and descendants. Completed external
effects are not repeated. Stream completion is independent of the structured result: an
already-completed stream stays completed. Allocation-dependent `memory.grow` backing refusal
returning -1 and leading to panic is a separate preexisting nondeterminism limitation. This is
not a universal isolation guarantee and introduces no fork or snapshot recovery.

A result await connects its caller to the awaited subtree in the call graph until it returns
(`OwnerLaneAwait`), including children retained after a body terminal, so a synchronous call back
into the waiting owner is detected as a deadlock. For an agent method or constructor that records
its result at the export's return, tool children settle before the result is recorded, and their
failure fails the invocation; tool children that the drain starts settle at its end
(`end_tool_parent` in `worker/invocation.rs`), before `AgentInvocationSettled`.

Owner failure selection is a runtime teardown boundary, like executor loss: unfinished durable
calls remain incomplete rather than applying guest cancellation or non-cancellable-drop policies.
This also prevents a pending producer from recording a false EOF while its Store is discarded.
An attachment write or terminal that the owner fence rejects abandons its call
(`abandon_if_owner_fenced` in `durable_host/tool/durability.rs`): the fence's `Cancelled` is not
the call's outcome, so the next generation repairs the `Start` in place. The same holds for a
`tool-stdin-closed` wait that the fence wakes: it abandons its call instead of recording the
`Cancelled` terminal, so the recovered caller keeps writing to the open stdin.

Typed stream projection requests read admission from its owning Store before receiving durable
items. Recorded observations replay from the consumer journal; opening a source waits for the
Store's replay-to-live transition and is forbidden during completed entity replay. Admission
retains the ordinary live-call and passive-wait guards. Losing the Store aborts the resident
projection during admission, source reads, or publication without recording a terminal or guest
cancellation; actual admission errors remain distinct from teardown.

### Tests

`tests/tool_streaming.rs::{concurrent_tool_attempt_identity_survives_reordered_admission_and_replay,
active_stream_crash_replays_pinned_activation_with_fresh_attachments,
deterministic_stream_crash_checkpoint_matrix,
capable_terminal_lane_return_and_delayed_publication_survive_crash}` and
`tests/tool_discovery.rs`. These use an in-process tokio crash-checkpoint server
(`CrashCheckpointServer` from `golem-worker-executor-test-utils`), so they stay within the no-external-process rule.
Middleware tests in `tests/tool_streaming.rs` additionally cover pinned multilayer traversal,
overlapping calls, detached observers, typed input/output projections and restart between items.
`tests/tool_streaming/result_cache.rs` covers the reuse of tool results; its fixtures put a random
number into every result, so equal results prove that a body did not run again.
