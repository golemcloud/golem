---
name: golem-cancel-queued-invocation
description: "Inspecting and canceling an invocation on an actor (agent): withdrawing a pending (queued) or scheduled one, or requesting that a running one stops. Use when checking the state or result of an invocation, listing an actor's invocations, or canceling, removing, or aborting an invocation."
---

# Inspecting and Canceling Invocations

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

## Background

A serial actor processes invocations one at a time. Rust, Go and MoonBit actors admit concurrent invocations by default. Select serial admission with `#[agent_definition(serial = true)]` in Rust, `Serial: true` in Go's `golem.Spec`, or `#derive.agent(serial)` in MoonBit. Other SDKs default to serial admission. When an invocation arrives while a serial actor is already busy, it is **enqueued** (queued) and waits until the current invocation finishes. An actor whose invocations overlap starts an arriving invocation while others run, up to its maximum number of running invocations; beyond that, the invocation is queued in the same way. A **scheduled** invocation waits until its scheduled time. Pending and scheduled invocations can be canceled before they start processing. A running invocation gets a cancel request instead: its code observes the request and decides when to return.

An invocation is selected in one of two ways:

- by its **actor and idempotency key**: set a key explicitly when triggering an invocation with `--idempotency-key`, or use `--idempotency-key -` to have Golem generate one;
- by its **invocation ID**, `<agent ID>.<UUID>`, as printed by `golem invocation list`.

The same idempotency key used for more than one method of the actor selects one invocation per method. `invocation get` shows all of them, each with its operation; `invocation cancel` needs `--method <METHOD>` to choose one, using the method name as shown in the Operation column of `golem invocation list`.

A key is found only for the account that made the invocation, and keys of invocations made through an HTTP route are never found by key. An invocation ID is resolved in the current environment; select another one with `--environment`.

## `invocation get` — Show an Invocation

```shell
golem invocation get --actor <AGENT_ID> --idempotency-key <IDEMPOTENCY_KEY>
golem invocation get <INVOCATION_ID>
```

Shows the invocation's state (`scheduled`, `pending`, `running`, `waiting`, `retrying`, `interrupted`, `completed`, `background-failed`, `failed` or `cancelled`), its operation and timestamps, and the result of a `completed`, `background-failed` or `failed` invocation. A `background-failed` invocation recorded its result, then the actor failed during the background work that the method started; `get` shows both the result and the error. The command exits with code **130** when the invocation, or one of the invocations that the key selects, was cancelled.

The full invocation also shows the recorded caller's original principal, immediate principal, and tokens with their makers. Claims stay hidden by default. Use `golem invocation get <INVOCATION_ID> --show-claims` to request them. This requires oplog read permission for the accepted request entry. The command reports a permission error if that permission is missing. An unknown request entry has no caller field. List responses remain summaries without caller details.

## `invocation list` — List the Invocations of an Actor

```shell
golem invocation list --actor <AGENT_ID>
```

Lists invocations newest change first. Filter with `--operation <METHOD>`, `--status <STATE>` (repeatable), `--kind method|constructor|tool`, `--since <RFC 3339 time>` and `--until <RFC 3339 time>`. Pages hold at most `--page-size` invocations (default 100); pass the printed cursor with `--cursor` to get the next page.

## `invocation cancel` — Cancel an Invocation

```shell
golem invocation cancel --actor <AGENT_ID> --idempotency-key <IDEMPOTENCY_KEY>
golem invocation cancel <INVOCATION_ID>
```

- Prints the invocation after the cancel: its state is `cancelled` when a pending or scheduled invocation was withdrawn
- A started invocation records a cancel request and keeps its state (`running`, `waiting`, ...); the output shows `Cancel requested: true`. The invocation ends `cancelled` when its code honours the request, or `completed` when it ignores it
- `--await` waits until the invocation ends and exits 0 when it ends `cancelled` or `completed`, and with an error when it ends `failed` or `background-failed`
- An invocation that already finished keeps its state and result. When its result is recorded while its background work still runs, it stays `completed`, and the request reaches the background work

### Examples

Cancel a queued invocation with a known idempotency key:
```shell
golem invocation cancel --actor 'CounterAgent("my-counter")' --idempotency-key my-key-123
```

Cancel a queued invocation in a specific environment:
```shell
golem invocation cancel --actor 'my-env/CounterAgent("my-counter")' --idempotency-key my-key-123
```

Request that a running invocation stops, and wait until it ends:
```shell
golem invocation cancel --await --actor 'CounterAgent("my-counter")' --idempotency-key my-key-123
```

## Typical Workflow

1. **Trigger an invocation** with an explicit idempotency key (so you can reference it later):
   ```shell
   golem actor invoke --trigger --idempotency-key my-batch-job 'CounterAgent("c1")' increment
   ```

2. **Check** that the invocation is still pending:
   ```shell
   golem invocation get --actor 'CounterAgent("c1")' --idempotency-key my-batch-job
   ```

3. **Cancel** the pending invocation before it starts:
   ```shell
   golem invocation cancel --actor 'CounterAgent("c1")' --idempotency-key my-batch-job
   ```

4. **Verify** the invocation was canceled (`get` reports `cancelled` and exits with code 130):
   ```shell
   golem invocation get --actor 'CounterAgent("c1")' --idempotency-key my-batch-job
   ```
