# Worker executor tests

- Load `writing-executor-tests` before writing, refactoring or reviewing these tests. It also applies to their test-utils helpers and runtime test coordination; the authoring rules live here.
- Test-running mechanics are in `testing`; durable-execution examples are in `understanding-durable-execution` (`reference/testing-patterns.md`). Tests here must never spawn external processes (see the repository `AGENTS.md`).

## File-backed test components

- For a precompiled component, use the tagged `PrecompiledComponent` dependency registered by `test_component!`. Reuse its `wasm_name` when the test needs the same file again.
- If the test needs a file without warming the analysis cache, declare a name-only test-r dependency with `label("golem.wasm", "<export-stem>")` and pass its value to the consumer. See `update_target!` in `hot_update.rs`. Include each distinct target the case reads, not every version in the module.
- For a variant created during the test, declare the input file. In-memory WAT needs no file label.

## Human-readable tests

- Write each test as setup, action, then checks. Split independent scenarios into separate tests. Give phases that must share state across a restart their own named functions. Do not drive different lifecycle scenarios through one function that branches on scenario strings or flags, even behind macros that generate separate test names. Replacing the strings with an enum does not fix that structure.
- Parameterize data only when setup, action and checks stay the same. For example, pending-call recovery and completed-call replay need separate scenario bodies; they may share a fixture and invocation helpers.
- Derive expected results and effect counts independently of the implementation under test. For a data matrix, pass explicit expectations at each test call site; do not compute the oracle through scenario dispatch or by copying the algorithm under test.
- Use `golem-worker-executor-test-utils` and `golem-test-framework::dsl::TestDsl` as the main test interface. Move repeated setup and protocol handling there only with at least two test callers in the change. Keep helpers for one test in its module. A named phase of one long test belongs there, not in the shared DSL.
- Return fixtures as structs with named fields, not positional tuples. Keep server handles with the fixture so their lifetime is visible.
- Build schema types and values with `IntoSchema`-derived structs, `data_value!`, or `IntoTypedSchemaValue`, rather than hand-built schema/value ADTs.
- Group checks by the guarantee they prove, using the testing-plan wording when available. Explain non-obvious assertions with messages. Match error codes or typed error variants with `assert_worker_error!` for invocation failures. If the contract exposes only text, match the typed outer error first and explain at the assertion why the text check is necessary.
- Put imports at module scope and use short imported paths; gate platform-specific imports with `#[cfg]`. Name repeated durations and oplog positions instead of repeating literals.
- Use a shared oplog-shape assertion for the invariants below. Make any permitted incomplete call or retained terminal explicit at the call site; do not weaken the common assertion for one scenario.
- A readability refactor must preserve every scenario, crash window, effect counter and assertion. Run the same affected tests before and after it.

## Prefer production behavior over test-only runtime plumbing

- Exercise lifecycle and concurrency behavior through production APIs, existing dependency boundaries, controllable I/O or resource contention, or colocated unit tests of the actual production primitive. Avoid feature-gated runtime fields or branches, test-only setters or private-state mutation, and always-on no-op hooks solely to pause a test.
- An unavoidable hook is an exception. Record beside its declaration the otherwise untestable guarantee, why production APIs, dependency gates and colocated tests cannot prove it, and what the hook observes or pauses. Include that rationale in the PR description. Keep the hook scoped to that guarantee; an existing hook is not permission to add another method without this rationale.
- Establish ordering with an entered dependency gate, controlled peer, held resource or direct polling of the actual primitive. Bound waits with `within(timeout, what, future)` from `golem_test_framework::dsl` and `GATE_TIMEOUT`, `SETTLE_TIMEOUT` or a named file constant. Wait for stdout with `WorkerLogEventStream::wait_for_stdout`.
- A timeout expiring, including `assert_pending` or `assert_pending_for`, proves only that a future did not finish during that interval. It does not prove the future reached a lock, polled Pending at a particular dependency or ran before another operation. Keep timing-contract checks separate from ordering proofs. Do not substitute sleeps, retries, reduced concurrency, weaker assertions or a copied state machine for causal synchronization.

Put a test double at the boundary where the executor leaves its process, and keep the
production code on the executor's side. To change some blob-storage operations, implement
`BlobStorageDecorator` and pass `wrap_blob_storage()`. For calls the executor makes to the worker
service, such as card transfers, start an `EmulatedWorkerService` and pass it with
`TestExecutorOverrides::with_worker_service`. To prepare, fork or open a session on an agent of
another executor, give it `WorkerServiceOptions::component_owner`, and reach it with
`EmulatedWorkerService::remote_rpc`. For permission cards that the registry keeps,
start an `EmulatedRegistryService`, add the initial cards, and pass it with `with_registry`.
Do not write another wrapper of `BlobStorageBackend`, `WorkerProxy` or `CardService` for these
cases.

## Rules for durability, replay and RPC tests

- **Count effects, not echoes.** Equal deterministic return values do not prove deduplication.
  Assert a provider-side counter (target agent counter, wrapped service call count, external
  stub) and, separately, that the next fresh invocation continues from that count.
- **Assert identity and execution count separately.** Capture the idempotency key each attempt
  carries (`TestExecutorOverrides::wrap_rpc`), assert equality, and assert one
  `AgentInvocationStarted` for it in the target oplog.
- **Crash at named windows.** Gate the crash before `Start`, after the effect but before `End`,
  after `End` before delivery, after `AgentInvocationFinished`, during the drain before
  `AgentInvocationSettled`, during snapshot load, and during an update, using `simulated_crash`,
  wrapped services, or a guest method that effects-then-traps.
- **Restart for real.** `executor.restart(Teardown::Drop | Shutdown | Release)` (in-process
  executor teardown and recreation over the same storage with the same start function — a
  genuine reconstruction, not OS process death; `restart_with` changes the overrides on purpose),
  or `simulated_crash`; a cursor reset or `resume` on a resident worker is not a restart.
  Then check both guest-visible state and oplog shape (`get_oplog`, `search_oplog`): one
  `Finished` per key; every `Start` in successfully settled history has a terminal, except a
  `LeaveIncompleteOnDrop` call that was in flight when the guest dropped it or its entity body was
  cancelled; any other
  incomplete `Start` is expected only where the crash was injected; no positional `Start`/`End`
  of an invocation after its `AgentInvocationSettled`, or after its terminal
  (`AgentInvocationFinished` or `AgentInvocationFailed`) when it writes no `Settled`
  (methods whose declared result type contains a stream, snapshot save and load
  including a manual update's, oplog-processor batches and external-tool invocations). `Start`/`End` entries between an invocation's terminal
  and its `Settled` are its background work and are expected. The exception is the terminal of a
  retained call or deferred destructor that a later invocation drives, or a task parked at a safe
  park point (see `src/worker/AGENTS.md`). Check these rules with `OplogShape` from
  `golem_test_framework::oplog` instead of a local copy, and name each exception with its
  builder method (`crashed_during`, `left_incomplete_on_drop`, `settled_by_later_invocation`,
  `in_flight`); select the entries of one call or invocation with `OplogView`.
- **Prove no repeated effect on completed replay.** Stop or count the dependency before the
  restart; replay of a completed call must not touch it.
- **Use asymmetric concurrent orderings.** Completion order must differ from initiation order in
  at least one permutation.
- **Streams and tool bodies: crash at checkpoints, assert by offset and by `Start`.** Crash the
  producer after a committed `StreamItems` and the consumer after a journaled item; assert each
  item is observed once and one terminal is recorded. Drive tool bodies to named checkpoints with
  the in-process `CrashCheckpointServer` and `PromiseCheckpointServer` from
  `golem-worker-executor-test-utils` (never an external process) and
  assert one entity terminal per `Start` and no repeated external effect on completed replay
  (the body's guest export does run again; count what it calls, not whether it ran).
- **Replay errors are findings.** `unexpected_oplog_entry`, "no matching Start", extra entries or
  a changed pending-completion set mean a determinism bug. Never retry, loosen, or add tolerance
  to make such a test green.
