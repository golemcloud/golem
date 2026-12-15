# RPC suspension and admission

Owned async RPC tasks register an activity when dispatched, including the interval before their
result is consumed (`durable_host/rpc/mod.rs::spawn_rpc_task_with_retry` and accessor result
waits). After `rpc_suspend_after` (default 30s), that activity may permit automatic suspension,
but only through the shared `OwnerSuspension` authority (`worker/suspension.rs`). Borrowed
synchronous RPC and preparation remain unclassified vetoes: raw sync RPC does not auto-suspend.
Every admitted primary/entity/native participant must be accounted for. A runtime blocked
witness alone is insufficient; an active outer poll, unknown non-root runtime task, active
journaling/publication or other unclassified work denies eligibility. Passive stream source
waits are tied to the current blocked owning Store, not treated as general idle work.
The owner policy in `RuntimeStore::drive` rechecks after `wait_suspend_check_interval`
(default 10s), following its initial `wait_suspend_grace`.

Once eligible, and before anything is persisted, each eligible RPC wait on an invocation registers
the waiting agent with the invocation's owner, at every attempt (`RpcWaitTarget`, the
`RegisterWaiter` invocation handle operation, `Worker::register_rpc_waiter` in
`worker/outcome/mod.rs`). The target looks up the invocation's result; when there is none, it
appends and commits a `RpcWaiterRegistered` hint, unless its status already holds the waiter, then
looks up the result again. The status fold keeps the waiters per invocation (`rpc_waiters`) and ignores
a registration after a result it still holds. So either the registration sees the committed
result or the terminal's `publish_completion` finds the registration in the folded status and
wakes the waiter through `resume_worker` with `wake` (only a `Suspended` or `Running` agent of
the same incarnation starts; nothing is created), then appends `RpcWaitersWoken`. A publish that
is not a result (an interrupt, a lost shard) wakes nobody. A start of the target wakes the waiters
of every invocation that has a result, so a crash before `RpcWaitersWoken` repeats the wake at the
target's next start; until then the waiter's fallback covers it. A fork turns a copied registration into `RpcWaitersWoken`. A registered wait
resumes by itself only after `rpc_wake_fallback_after` (default 10m), which covers a lost wake.
The target retries a wake that fails a few times with a short backoff; when a wake still fails, it
does not record `RpcWaitersWoken`, so the next start of the target repeats the wake. A wait
whose registration was refused (an ephemeral or tool target, no authority), failed, or did not
answer within 5s polls every `rpc_poll_after` (default 5s), so a slow or unreachable target delays
the suspension by at most 5s. A registration that finds the result committed holds off the
suspension check, because the live RPC returns it. An awaited call's target sits on its RPC task's
activity; the import's wait follows that task (`RpcResume::With`) and adds no deadline. A resume
that arrives between the invocation loop's decision to suspend and the stop is repeated after the
stop (`stop_suspended`).

The executor then persists the earliest wakeup among the owner's waits. After persistence, the
same activity revision and eligibility are revalidated; readiness or new work invalidates stale
evidence. Owned P2 timer-only `poll`/`block` dispatch (`durable_host/io/poll.rs`) releases the
Store borrow and preserves timer indices, including duplicates; other pollables and `ready` are
not generally adapted. The worker then suspends and later follows ordinary
Store reconstruction, reusing the same logical RPC key. This is proactive resource scheduling,
not a recoverability boundary: it never gates explicit interruption or arbitrary Store loss. It
adds no recovery mechanism, RPC deadline, cleanup barrier, lifecycle protocol or overcommit;
its only immediate start repeats a resume that arrived during the stop (`stop_suspended`).
Runtime observations supply facts, not suspension authority. Existing timestamped Suspend,
interruption/retirement precedence and discard/replay remain unchanged.
Unclassified borrowed waits (`durable_host/suspendable_wait.rs::wait_for_ready`) only observe
readiness and interruption.

RPC preparation acquires no target execution capacity. An execution-needing target invocation
durably enqueues its acceptance prefix before reporting acceptance; caller cancellation cannot
tear that prefix apart. Settled read-only cache hits and coalesced followers intentionally persist
no separate invocation, result, or alias. Only the executing miss owner uses normal durable
admission.
