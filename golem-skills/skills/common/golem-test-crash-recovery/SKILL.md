---
name: golem-test-crash-recovery
description: "Simulating a crash on an actor (agent) for testing crash recovery. Use when testing durable execution, verifying state recovery after failures, or validating that an actor correctly resumes from its operation log."
---

# Testing Crash Recovery

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

## `agent simulate-crash` — Simulate a Crash

Simulates a crash on an actor for testing purposes. The actor starts recovering and resuming immediately by replaying its operation log.

This is useful for verifying that an actor's durable state is correctly persisted and that it can recover from unexpected failures without data loss.

```shell
golem actor simulate-crash <AGENT_ID>
```

### What Happens

1. The actor's execution is interrupted (simulating a process crash)
2. The actor immediately begins recovery by replaying its operation log
3. Once recovery completes, the actor resumes normal operation

> **Replay is slow? Don't try to skip oplog writes.** Durable actors always write to the oplog by design — there is no way to opt out of persistence for a durable actor. If recovery is slow because the oplog has grown large (long-running actors, frequent state changes, heartbeats, polling loops, recurring tasks), the correct fix is **snapshot-based recovery**: enable periodic snapshotting so recovery starts from the latest snapshot instead of replaying the full history. See the language-specific `golem-custom-snapshot-*` skill.

### When to Use

- **Testing durability**: Verify that actor state survives crashes and is correctly restored
- **Validating sagas**: Ensure completed steps replay, incomplete calls recover at their own `Start`, and compensation-and-loop attempts keep their history after a crash
- **Debugging recovery issues**: Reproduce crash-recovery scenarios to diagnose problems with state restoration

### Examples

Simulate a crash on an actor:
```shell
golem actor simulate-crash <AGENT_ID>
```

Typical test workflow — invoke a method, simulate a crash, then verify state is preserved:
```shell
golem actor invoke <AGENT_ID> <METHOD> [ARGS]
golem actor simulate-crash <AGENT_ID>
golem actor invoke <AGENT_ID> <GETTER_METHOD>
```
