# Retries: individual call repair

Owner: `durable_host/durability/retry/mod.rs`, `durable_host/mod.rs::on_invocation_failure`,
`worker/invocation_loop.rs` and the status fold.

## Two paths, one budget

A retryable durable host call can retry inline under the same `Start`, or fall back to a trap
that lets the outer loop discard the Store, wait, reconstruct and repair the incomplete call.
Neither path reruns completed neighboring effects or deletes a guest workflow's history.
A deterministic guest trap fails the invocation; it is not an application retry mechanism.

Each semantic retry records an `Error { kind: Invocation, retry_from, retry_policy_state, .. }`
hint. The attempt count combines in-memory attempts with recorded errors for the same
`retry_from`. Reconstruction resets the in-memory count, not the recorded budget.

For a policy containing `TimeBox`, the durable state retains the first-decision timestamp and a
monotonic elapsed high-water mark. Evaluation uses `max(previous_elapsed, now - started_at)`;
restart and backward wall-clock steps cannot reset the budget. The first decision sees zero
elapsed, and `elapsed >= limit` gives up.

## Inline retry eligibility

All four function types can retry transient failures inline. Protocols can exclude operations
such as RDBMS transaction statements. For calls that enter the loop,
`InFunctionRetryState::decide_retry_with_properties` checks that:

1. A named policy matches the available `RetryProperties` and returns `Retry(delay)`.
2. The delay is at most `max_in_function_retry_delay`, or the call waits durably
   (`DurableExecutionState::durable_wait`) and the delay is at most `MAX_DURABLE_RETRY_WAIT`.

Inline retry does not authorize repair of an incomplete child call. On replay,
`can_reexecute_on_incomplete_replay` checks whether the call has no parent or its protocol owner
authorized repair. See `transient_failures_retry_inline_for_all_top_level_function_types` and
`child_repair_requires_owner_authorization_for_every_function_type` in `durability/retry/tests.rs`.

Resolution selects the highest-priority applicable policy with one three-valued predicate evaluator:
match, no match, or missing property. `And` and `Or` short-circuit on a decisive left operand;
otherwise the other operand can decide the result even when a property is missing. `Not` preserves
a missing result. A missing selector or required `FilteredOn` body property permits fallback to
another named policy. A present-but-false body filter instead gives up within the selected policy;
it does not select a lower-priority policy. In a selected `Union` or `AndThen`, a missing branch
gives up and its sibling decides; `Intersect` requires both branches to apply. A transport failure
has no `status-code`, so a status-code-only policy does not prevent inline retry under the default
policy. Other predicate evaluation errors still fail resolution.

## Durable backoff wait

A call waits durably when it runs through an accessor with a runtime activity, on a durable
agent outside snapshotting mode. Such a call can wait beyond the normal delay threshold in-function
(`wait_retry_backoff`): the wait is a runtime timer of the call's activity, as a guest sleep is.
Sibling tasks keep running, and the suspension coordinator sees the wait as passive, so it can
suspend the agent and schedule its wakeup at the deadline instead of holding an idle Store. The
direct `&mut ctx` path, ephemeral agents and snapshot mode keep the threshold and the trap
fallback. P3 HTTP sends, response-body resumption, accessor host calls and awaited agent RPC
(`rpc/invoke_and_await.rs`, which re-sends with the same idempotency key) wait durably; streaming
RPC and DNS lookups do not. A P3 HTTP send waits durably while its request body can become
resendable (`may_replay_after_send_failure`): nothing was pulled yet, or every pulled frame is
recorded. For a status retry, the send revokes the rejected attempt and settles accepted frame recordings without waiting for request EOF. The next attempt replays the recorded prefix and continues the same live writer, so a guest can keep its upload open until it reads the response. Durable and ephemeral agents retain the selected retry budget and HTTP key. Recording settlement and backoff observe interruption; a durable interrupted send retains its incomplete `Start` for ordinary reconstruction.

Before a transport retry, the send bounds the body drain to one second: a guest writer can wait for the response before
closing. If the body stays open, the send first settles accepted frame recordings. A durable
agent then restarts with its `Start` incomplete. Reconstruction resends the recorded prefix and
resumes the writer; the already-recorded retry pays for that attempt. An ephemeral agent cannot
reconstruct: its next send attempt replays the settled prefix and continues with the live writer
in the same Store. A guest body error or a failed recording keeps the existing failure handling.

An observational HTTP send cannot retry inline. It evaluates the selected status policy with
the original HTTP properties and carries its verdict and state into trap recovery. It does not
resolve the policies again with a generic transient error. A non-matching body filter or an
exhausted status policy returns the response to the guest.

Every in-function retry `Error` of an accessor call carries `retry_at`, the wall-clock deadline
of its backoff, and `retrying_start_index`, the `Start` of the call that waits. The status fold
keeps the latest deadline per waiting call (`AgentStatusRecord::current_retry_at`) and drops it
at that call's `End` or `Cancelled` and at invocation boundaries. Calls that share a retry point,
such as the calls of one entity body, therefore never wait for each other's deadline, and a
cancelled call's deadline does not delay a later call. While a call waits, the agent stays
`Retrying`: the entries of calls that run beside it, such as the `End` of an HTTP request's
trailers write, do not set it to `Running`; the waiting call's own `End` or `Cancelled` does
(`a_call_that_waits_out_its_retry_backoff_keeps_the_agent_retrying_until_its_own_end`). The direct path records no
`retrying_start_index`; it never waits durably. When a suspension, interrupt or crash ends the
wait, the call's `Start` stays incomplete. Repair of that `Start` first waits `retry_at − now`
(`wait_recorded_retry_backoff`), so a restart or a sibling's wakeup does not shorten the
backoff, and a deadline that passed during the outage retries at once. Recomputing the delay
on repair would not do: jitter makes it nondeterministic.

| Call | Delay ≤ threshold | Delay > threshold |
|------|-------------------|-------------------|
| Accessor call with runtime activity, durable agent, not snapshotting | inline, runtime timer | inline, runtime timer |
| Direct `&mut ctx` call, ephemeral agent, snapshot mode | inline, `tokio` sleep | `FallBackToTrap` |

An exhausted or absent policy does not authorize an unsafe effect. The failure is persisted and
returned when the host path has no applicable retry. External peers must deduplicate ambiguous
remote writes; there is no guest idempotence mode.

## HTTP stays host-owned

HTTP uses Preview 3; Preview 2 HTTP is not supported. Rust applications use `golem_rust::http`.
Transport retries, opt-in `status-code` retries, request-body reconstruction and response-body
resumption remain host responsibilities. Status retries require a predicate that explicitly
references `status-code`; a catch-all policy does not retry HTTP responses.

Response-read recovery in the same session requires a complete request-body recording. If the upload is still open, return `HttpResponseIncomplete` without waiting for EOF or resending. The transmission future still belongs to the original send; response recovery must not report success for a different upload. Restart reconstruction continues to use recorded frames.

An incomplete eligible send repairs its own recorded `Start` with the same derived idempotency
key. Body resumption preserves bytes already observed by the guest. A Range response must start
at the delivered offset, or a full response must match the delivered prefix before any new bytes
are exposed. A mismatched response ends with `HttpResponseIncomplete`, not a spliced body.

Loss of a response does not prove that the peer failed to apply the write; exactly-once requires
peer deduplication. The host retains request identity across retries.

## Infrastructure reconstruction

A temporary failure to read Golem's recovery data is not an HTTP result or a semantic retry.
`RecoveryRequired` leaves the affected call unfinished, retires the Store and filesystem window,
and uses infrastructure backoff. `Error { kind: Recovery, retry_policy_state: None, .. }` neither
advances nor resets semantic retry state. The accepted invocation and its key remain pending.
Missing or malformed payloads and replay divergence are permanent, not reasons to loop forever.
Interruption, quota suspension and shard loss retain their typed lifecycle meaning. Ephemeral
agents remain fail-stop.

## Guest workflows and handle loss

SDK sagas compensate successful steps in reverse order and loop in guest code for another
attempt. New calls append to the oplog; earlier attempts and compensations remain. After complete
rollback, infallible helpers resolve verb `saga`, noun the agent URN, with `attempt`/`error-kind`.
`next-retry-delay` uses the existing evaluator with an opaque binary continuation, durable clocks
and durable timers. When no rule matches, use the agent default. Unbounded policies return a typed error;
count/time/never exhaustion and selector/evaluator errors retain the original failure.
Compensation failure stops retries and must not be reported as complete rollback. Caught failures
in TS, Effect, Scala and Go compensate in reverse order; fallible helpers propagate the original
exception/panic only after complete rollback. Effect external cancellation stops retries while
retaining original and compensation evidence in Cause; self-interruption can be policy-retried.
Rust WASM panic aborts without compensation; Result failures, including infallible-helper
exhaustion and partial rollback, stay typed. MoonBit exposes the retry API without a saga helper.

A nonresumable handle reports typed loss after reconstruction. RDBMS result streams and
transactions return `ResourceLost`, not a reopened
query or transaction. Application code explicitly opens
and initializes another session and decides what pending traffic is safe to resend. Typed loss is
not evidence that an earlier write was undelivered.

External operators can revert/fork at validated cuts. Guests cannot disable recording or set an
execution cursor. `oplog-commit` remains a replication barrier, not an external transaction commit.

## Verification

Test inline success and fallback to reconstruction through the public host interface. Assert one
`Start`, the missing terminal appended under that same identity, preserved neighboring results,
and stable upstream keys. Count upstream effects as well as attempts. For nonresumable resources,
assert typed loss without a silent reconnect or resend. See `tests/in_function_retry/p3.rs`,
`tests/http/concurrent_recovery.rs`, `tests/retry_lifecycle.rs`, and `tests/retry_policies.rs`.
