---
name: golem-resume-agent
description: "Resuming a Golem agent. Use when continuing a suspended, interrupted, or retrying agent at once via the CLI, or when asked to pause, stop, or interrupt an agent."
---

# Resuming an Agent

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the agent's language — refer to the language-specific invocation skills for the exact syntax.

## `agent resume` — Continue an Agent at Once

Continues a durable agent that is `Suspended`, `Interrupted`, `Retrying`, or `Idle`, without waiting for its next invocation or its next retry. Golem interrupts an agent on its own, for example to clean up an unfinished HTTP request; an interrupted agent also continues when it is next used. Explicit resume fails for ephemeral agents. After resume, the status depends on the work: it can be `Running`, `Idle`, or `Suspended`.

```shell
golem agent resume <AGENT_ID>
```

**Note:** A resume of a `Running` agent is refused. A resume of a `Failed` or `Exited` agent fails.

### Examples

Resume a specific agent instance:
```shell
golem agent resume 'CounterAgent("my-counter")'
```

Resume an agent in a specific environment:
```shell
golem agent resume 'my-env/CounterAgent("my-counter")'
```

## Stopping or Restarting an Agent

There is no command that interrupts or pauses an agent. Instead:

- To stop an agent's work for good, delete the agent (see `golem-delete-agent`):
  ```shell
  golem agent delete 'CounterAgent("my-counter")' --yes
  ```
- To restart an agent from its oplog, as after a real crash, simulate a crash (see `golem-test-crash-recovery`):
  ```shell
  golem agent simulate-crash 'CounterAgent("my-counter")' --yes
  ```

## Typical Workflow (Durable Agents)

1. **Check** the agent's status (`Suspended`, `Interrupted`, `Retrying`, or `Idle`):
   ```shell
   golem agent get 'CounterAgent("my-counter")'
   ```

2. **Resume** the agent:
   ```shell
   golem agent resume 'CounterAgent("my-counter")'
   ```

3. **Verify** the agent has resumed; expect `Running`, `Idle`, or `Suspended` depending on its work:
   ```shell
   golem agent get 'CounterAgent("my-counter")'
   ```
