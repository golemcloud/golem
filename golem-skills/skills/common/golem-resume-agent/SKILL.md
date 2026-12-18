---
name: golem-resume-agent
description: "Resuming a Golem actor (agent). Use when continuing a suspended, interrupted, or retrying actor at once via the CLI, or when asked to pause, stop, or interrupt an actor."
---

# Resuming an Actor

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

## `agent resume` — Continue an Actor at Once

Continues a durable actor that is `Suspended`, `Interrupted`, `Retrying`, or `Idle`, without waiting for its next invocation or its next retry. Golem interrupts an actor on its own, for example to clean up an unfinished HTTP request; an interrupted actor also continues when it is next used. Explicit resume fails for ephemeral actors. After resume, the status depends on the work: it can be `Running`, `Idle`, or `Suspended`.

```shell
golem actor resume <AGENT_ID>
```

**Note:** A resume of a `Running` actor is refused. A resume of a `Failed` or `Exited` actor fails.

### Examples

Resume a specific actor instance:
```shell
golem actor resume 'CounterAgent("my-counter")'
```

Resume an actor in a specific environment:
```shell
golem actor resume 'my-env/CounterAgent("my-counter")'
```

## Stopping or Restarting an Actor

There is no command that interrupts or pauses an actor. Instead:

- To stop an actor's work for good, delete the actor (see `golem-delete-agent`):
  ```shell
  golem actor delete 'CounterAgent("my-counter")' --yes
  ```
- To restart an actor from its oplog, as after a real crash, simulate a crash (see `golem-test-crash-recovery`):
  ```shell
  golem actor simulate-crash 'CounterAgent("my-counter")' --yes
  ```

## Typical Workflow (Durable Actors)

1. **Check** the actor's status (`Suspended`, `Interrupted`, `Retrying`, or `Idle`):
   ```shell
   golem actor get 'CounterAgent("my-counter")'
   ```

2. **Resume** the actor:
   ```shell
   golem actor resume 'CounterAgent("my-counter")'
   ```

3. **Verify** the actor has resumed; expect `Running`, `Idle`, or `Suspended` depending on its work:
   ```shell
   golem actor get 'CounterAgent("my-counter")'
   ```
