---
name: golem-redeploy-agents
description: "Redeploying existing actors (agents) by deleting and recreating them. Use when asked to redeploy actors, reset actor state while keeping the same key, or force actors to start fresh with the latest component version."
---

# Redeploying Existing Actors

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## Overview

Redeploying an actor means **deleting** it and **recreating** it from its constructor parameters and stored per-actor environment and local configuration overrides, but using the currently deployed component version. A **keyed** actor is recreated with its key, so it keeps its actor ID. An actor **without a key** is recreated from its constructor parameters, env and config with a **new actor ID**; the old ID no longer reaches it. Defaults come from that component, so effective environment variables and configuration can change. Unlike an in-place update, redeployment destroys the actor's execution state, including its operation log (oplog) and internal WASM state. Guest key-value storage is scoped by environment, bucket, and key, not by the actor lifecycle: redeploy and reset do not clear it. Clean up application KV data separately when a fully clean start is required.

Use redeployment when:

- The actor's persisted state is incompatible with the new component version and cannot be migrated via snapshot-based updates.
- You want to force a clean start for all actors without manually deleting and recreating them one by one.
- During iterative development when preserving actor state is not important.

If you need to preserve actor state across component version changes, use **update** (`--update-actors`) instead — see the `golem-update-running-agents` skill.

## Method 1: Redeploy During Deploy

The simplest approach — pass `--redeploy-actors` to `golem deploy`:

```shell
golem deploy --yes --redeploy-actors
```

This applies deployment changes, if any, and then processes existing **durable** actors across **all components in the resulting deployment**, including unchanged components. Redeployment also runs when there is no deployment diff. Ephemeral actors are not enumerated for redeployment.

1. Lists the durable actors of each deployed component.
2. Deletes each actor (destroying its oplog and stored state).
3. Recreates each actor from its constructor parameters and stored per-actor environment and local configuration overrides, using the currently deployed component and its defaults. A keyed actor keeps its actor ID; an actor without a key gets a new actor ID, which the CLI reports (`recreatedAgentId` in structured output).

### Comparison with Other Post-Deploy Flags

| Flag | Behavior |
|------|----------|
| `--redeploy-actors` | Delete and recreate actors (loses execution state, retains guest KV data) |
| `--update-actors <MODE>` | Update actors in-place via oplog replay (`auto`) or snapshots (`manual`) — preserves state |
| `--reset` | Deploy, then delete existing actors of the deployed components; their state is lost, and the environment is retained |

These flags are mutually exclusive — only one can be used at a time; the CLI rejects combining them.

Unlike `--redeploy-actors`, `--reset` does not recreate actors; they are created again on invocation. It does not clear domains, HTTP and MCP deployments, secrets, retry policies, plugins, or component revision history. The deployment still reconciles the manifest and can update these resources. Reset also permits incompatible component configuration changes and replacement of incompatible actor secrets.

## Method 2: Environment-Level Default

You can configure `--redeploy-actors` as the default behavior for an environment in the application manifest (`golem.yaml`). This is useful during development so you don't have to pass the flag every time:

```yaml
environments:
  local:
    cli:
      redeployAgents: true
```

With this configuration, every `golem deploy` targeting the `local` environment will automatically redeploy actors. Passing `--update-actors`, `--redeploy-actors`, or `--reset` on the command line overrides this setting.

## What Gets Preserved

| Aspect | Preserved? |
|--------|------------|
| Key and actor ID of a keyed actor | ✅ Yes |
| Actor ID of an actor without a key | ❌ No — recreated with a new actor ID (`recreatedAgentId`) |
| Constructor parameters | ✅ Yes |
| Stored per-actor environment overrides | ✅ Yes — effective defaults can change |
| Stored per-actor local configuration overrides | ✅ Yes — effective defaults can change |
| Component configuration defaults | ❌ No — taken from the currently deployed component |
| Component version | ❌ No — upgraded to latest |
| Operation log (oplog) | ❌ No — deleted |
| Internal WASM state | ❌ No — reset |
| Guest KV storage data | ✅ Yes — separate application cleanup is required |

## When to Use Redeploy vs. Update vs. Reset

| Scenario | Recommended Approach |
|----------|---------------------|
| Iterative development, state doesn't matter | `--redeploy-actors` or `--reset` |
| Backward-compatible code change, preserve state | `--update-actors auto` |
| Breaking change with snapshot migration implemented | `--update-actors manual` |
| Breaking change, no snapshot migration, state expendable | `--redeploy-actors` |
| Clear existing actor state without recreating actors | `--reset` |

## Example Workflow

```shell
# 1. Make code changes to your component

# 2. Deploy and redeploy all actors
golem deploy --yes --redeploy-actors

# 3. Verify actors are running with the new version
golem actor list --component-name my-component
```

## Notes

- Redeployment requires confirmation in interactive mode. Always pass `--yes` to skip the prompt.
- If no actors exist for a component, the redeploy step is skipped with a warning.
- Redeployment is performed sequentially — actors are deleted and recreated one at a time.
