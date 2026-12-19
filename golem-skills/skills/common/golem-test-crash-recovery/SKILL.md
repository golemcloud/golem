---
name: golem-test-crash-recovery
description: "Simulating a crash on an actor (agent) for testing crash recovery. Use when testing durable execution, verifying state recovery after failures, or validating that an actor correctly resumes from its operation log."
---

# Testing Crash Recovery

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

## `agent simulate-crash` — Simulate a Crash

Simulates a crash on an actor for testing purposes. A durable actor recovers at once by replaying its operation log and continues its running invocation. An ephemeral actor cannot recover, so the invocation that it runs fails.

This is useful for verifying that an actor's durable state is correctly persisted and that it can recover from unexpected failures without data loss.

```shell
golem actor simulate-crash <AGENT_ID> --yes
```

Simulating a crash asks for interactive confirmation; pass `--yes` (`-Y`) when running non-interactively. Without it, a non-interactive run exits with an error and does not crash the actor.

### What Happens

A simulated crash acts only on an actor that is running, suspended or retrying. For an idle, interrupted, failed or exited actor, the command succeeds but changes nothing, and the oplog gets no `SIMULATED CRASH` entry.

1. The actor's execution is interrupted (simulating a process crash), and the oplog records a `SIMULATED CRASH` entry
2. A durable actor begins recovery by replaying its operation log. A suspended actor that is not loaded recovers only at its next wakeup, for example when its sleep or its promise completes
3. Once recovery completes, the durable actor resumes normal operation

For an ephemeral actor, the invocation that it runs fails instead, because an ephemeral actor cannot restart in process.

> **Replay is slow? Don't try to skip oplog writes.** Durable actors always write to the oplog by design — there is no way to opt out of persistence for a durable actor. If recovery is slow because the oplog has grown large (long-running actors, frequent state changes, heartbeats, polling loops, recurring tasks), the correct fix is **snapshot-based recovery**: enable periodic snapshotting so recovery starts from the latest snapshot instead of replaying the full history. See the language-specific `golem-custom-snapshot-*` skill.

### When to Use

- **Testing durability**: Verify that actor state survives crashes and is correctly restored
- **Validating sagas**: Ensure completed steps replay, incomplete calls recover at their own `Start`, and compensation-and-loop attempts keep their history after a crash
- **Debugging recovery issues**: Reproduce crash-recovery scenarios to diagnose problems with state restoration

### Examples

Simulate a crash on an actor:
```shell
golem actor simulate-crash <AGENT_ID> --yes
```

Typical test workflow — start a long-running invocation, crash the actor while it runs, then verify that it recovered and kept its state. A crash after the method finished would hit an idle actor and change nothing:
```shell
golem actor invoke --trigger <AGENT_ID> <LONG_RUNNING_METHOD> [ARGS]
golem actor get <AGENT_ID>                     # repeat until the status is Running
golem actor simulate-crash <AGENT_ID> --yes
golem actor oplog <AGENT_ID>                   # check for a SIMULATED CRASH entry
golem actor invoke <AGENT_ID> <GETTER_METHOD>  # once the long-running method finished
```
