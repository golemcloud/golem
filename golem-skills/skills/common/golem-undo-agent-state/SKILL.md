---
name: golem-undo-agent-state
description: "Reverting actor (agent) state by undoing operations. Use when reverting invocations, rolling back actor state, or recovering from errors by undoing recorded operations."
---

# Undoing Actor State

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

## `agent revert` — Undo Operations

Reverts an actor by undoing its last recorded operations. Useful for recovering from errors or unwanted state changes.

```shell
golem actor revert <AGENT_ID> [OPTIONS]
```

### Flags

| Flag | Description |
|------|-------------|
| `--last-oplog-index <INDEX>` | Revert to a specific oplog index. Cannot be combined with `--number-of-invocations`. |
| `--number-of-invocations <N>` | Revert the last N invocations. Cannot be combined with `--last-oplog-index`. |

### Examples

Revert the last invocation:
```shell
golem actor revert <AGENT_ID> --number-of-invocations 1 --yes
```

Revert to a specific oplog index (use `agent oplog` to find the index):
```shell
golem actor revert <AGENT_ID> --last-oplog-index 42 --yes
```

Reverting is destructive and asks for interactive confirmation; pass `--yes` (`-Y`) when running non-interactively.
