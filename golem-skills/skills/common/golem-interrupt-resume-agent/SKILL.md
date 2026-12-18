---
name: golem-interrupt-resume-agent
description: "Interrupting and resuming a Golem actor (agent). Use when pausing, suspending, interrupting, or resuming an actor instance via the CLI."
---

# Interrupting and Resuming an Actor

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

## `agent interrupt` — Pause an Actor

Interrupts a running actor, stopping its execution. A durable actor preserves its state and transitions to `Interrupted`. This is not a maintenance lock: a new invocation can start an interrupted durable actor without an explicit resume. Stop incoming invocations separately if the actor must remain interrupted.

```shell
golem actor interrupt <AGENT_ID>
```

### When to Use

- Stop the current execution of an actor
- Stop a long-running or misbehaving actor without deleting it
- Inspect a durable actor's state after stopping incoming invocations and interrupting it

**Note:** Actors in `Running`, `Suspended`, or `Retrying` can be interrupted. Requests for `Idle`, `Failed`, `Exited`, or already `Interrupted` actors are ignored. Suspension (for example during a long sleep) is automatic and does not prevent interruption.

### Examples

Interrupt a specific actor instance:
```shell
golem actor interrupt 'CounterAgent("my-counter")'
```

Interrupt an actor in a specific environment:
```shell
golem actor interrupt 'my-env/CounterAgent("my-counter")'
```

## `agent resume` — Resume an Interrupted Actor

Resumes a durable actor that was previously interrupted, continuing its persisted execution. Explicit resume fails for ephemeral actors. After resume, the status depends on the work: it can be `Running`, `Idle`, or `Suspended`.

```shell
golem actor resume <AGENT_ID>
```

### Examples

Resume a specific actor instance:
```shell
golem actor resume 'CounterAgent("my-counter")'
```

Resume an actor in a specific environment:
```shell
golem actor resume 'my-env/CounterAgent("my-counter")'
```

## Typical Workflow (Durable Actors)

First stop incoming invocations if the actor must stay interrupted during inspection.

1. **Interrupt** the actor to pause execution:
   ```shell
   golem actor interrupt 'CounterAgent("my-counter")'
   ```

2. **Verify** the actor is interrupted (status shows `Interrupted`):
   ```shell
   golem actor get 'CounterAgent("my-counter")'
   ```

3. **Resume** the actor when ready:
   ```shell
   golem actor resume 'CounterAgent("my-counter")'
   ```

4. **Verify** the actor has resumed; expect `Running`, `Idle`, or `Suspended` depending on its work:
   ```shell
   golem actor get 'CounterAgent("my-counter")'
   ```
