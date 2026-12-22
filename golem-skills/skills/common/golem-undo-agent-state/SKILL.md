---
name: golem-undo-agent-state
description: "Reverting actor (agent) state by undoing operations. Use when reverting invocations, rolling back actor state, or recovering from errors by undoing recorded operations."
---

# Undoing Actor State

Use `actor revert` to return one actor to an earlier state. To change its code, update the actor. To change which release new actors use, roll back the deployment.

**Reverting permanently discards later history.** It cannot undo external writes. Pause new requests, confirm the environment and actor, and use `golem actor oplog` to choose a recovery point before running a command.

Replace `<AGENT_ID>` with the actor’s ID or its quoted key. The commands work with both `golem` and `golem-cli`.

## `actor revert` — Undo Operations

Choose exactly one option. Review the target before confirming.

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
golem actor revert <AGENT_ID> --number-of-invocations 1
```

Alternatively, replace `<INDEX>` with the last entry you want to keep.
```shell
golem actor revert <AGENT_ID> --last-oplog-index <INDEX>
```

For unattended use, `--yes` skips confirmation. Verify the target and recovery point before authorizing automation.

## Verify the result

Check the actor’s status with `golem actor get <AGENT_ID>` and review the retained history with `golem actor oplog <AGENT_ID>`. Read a known value and reconcile external effects before resuming requests.
