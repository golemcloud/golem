---
name: golem-delete-agent
description: "Deleting an actor (agent) instance. Use when removing, deleting, or destroying a running or idle actor instance via the CLI."
---

# Deleting an Actor

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

## `actor delete` — Delete an Actor Instance

Permanently removes an actor instance and all its associated state (oplog, memory, etc.).

```shell
golem actor delete <AGENT_ID> --yes
```

Deleting is destructive and asks for interactive confirmation; pass `--yes` (`-Y`) when running non-interactively. Without it, a non-interactive run exits with an error and deletes nothing.

### Examples

Delete a specific actor instance:
```shell
golem actor delete 'CounterAgent("my-counter")' --yes
```

Delete an actor in a specific environment:
```shell
golem actor delete 'my-env/CounterAgent("my-counter")' --yes
```
